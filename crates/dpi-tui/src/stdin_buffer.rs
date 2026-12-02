// Stdin buffering: reassemble complete input sequences from partial chunks.
//
// Ported from packages/tui/src/stdin-buffer.ts. stdin data arrives in chunks that split escape
// sequences, so a mouse report like `\x1b[<35;20;5m` can arrive as `\x1b`, `[<35`, `;20;5m`. Emitting
// those pieces as keystrokes would type text into the editor, so this buffer holds a partial
// sequence until it recognises the whole thing.
//
// Deviation from the original: the TypeScript version schedules a `setTimeout` to flush an
// ambiguous buffer (a lone ESC has to become the Escape key eventually, even if the rest never
// arrives). Rust has no ambient event loop, so instead of owning a timer this buffer reports how
// long to wait through [`StdinBuffer::timeout_ms`] and the caller calls [`StdinBuffer::flush`] when
// it elapses. The behaviour is identical; only who owns the clock changed.

/// Default wait for the rest of an incomplete keyboard or mouse sequence.
pub const DEFAULT_SEQUENCE_TIMEOUT_MS: u64 = 50;

/// Default wait after a lone ESC before treating it as the Escape key.
pub const DEFAULT_ESCAPE_TIMEOUT_MS: u64 = 10;

const ESC: char = '\x1b';
const BRACKETED_PASTE_START: &str = "\x1b[200~";
const BRACKETED_PASTE_END: &str = "\x1b[201~";

/// One thing the buffer emits: a complete sequence, or the content of a bracketed paste.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdinEvent {
    /// A complete input sequence, ready to be matched as a key.
    Data(String),
    /// Pasted text, with the bracketed-paste markers removed.
    Paste(String),
}

/// How much data is needed before a sequence is complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Completeness {
    Complete,
    Incomplete,
    NotEscape,
}

/// Whether the data starts a delimited terminal reply (OSC, DCS or APC).
fn is_control_string(data: &str) -> bool {
    data.starts_with("\x1b]") || data.starts_with("\x1bP") || data.starts_with("\x1b_")
}

/// Recognise the headers of the terminal replies that must not be split into keystrokes.
///
/// Until one of these headers is complete the input may still be a batch of legacy Alt keystrokes,
/// so a partial match holds the buffer instead of flushing it.
fn has_terminal_reply_header(data: &str) -> bool {
    let Some(rest) = data.strip_prefix('\x1b') else {
        return false;
    };
    // OSC 10/11 (colors), OSC 4 (palette), OSC 7501 (program status query).
    if let Some(osc) = rest.strip_prefix(']') {
        if osc.starts_with("10;") || osc.starts_with("11;") {
            return true;
        }
        if let Some(palette) = osc.strip_prefix("4;") {
            // `4;<upto 3 digits>;`
            let digits = palette.chars().take_while(char::is_ascii_digit).count();
            if digits > 0 && digits <= 3 && palette[digits..].starts_with(';') {
                return true;
            }
            return false;
        }
        return osc.starts_with("7501;?");
    }
    // XTVersion reply, e.g. `\x1bP>|name(version)\x1b\\`.
    if let Some(dcs) = rest.strip_prefix('P') {
        return dcs.starts_with(">|");
    }
    // Kitty graphics reply, e.g. `\x1b_Gi=1,a=T;...`.
    if let Some(apc) = rest.strip_prefix('_') {
        return apc
            .strip_prefix('G')
            .is_some_and(kitty_graphics_header_complete);
    }
    false
}

/// Check a Kitty graphics APC payload against the original's `_G(?:[a-z]=\d+,)*[a-z]=\d+;`.
///
/// The header must be one or more single-lowercase-letter numeric pairs, comma separated, and end
/// with a `;` that starts the body.
fn kitty_graphics_header_complete(payload: &str) -> bool {
    let Some((header, _body)) = payload.split_once(';') else {
        return false;
    };
    let mut count = 0usize;
    for pair in header.split(',') {
        let mut chars = pair.chars();
        let Some(key) = chars.next() else {
            return false;
        };
        if !key.is_ascii_lowercase() {
            return false;
        }
        let Some('=') = chars.next() else {
            return false;
        };
        let value: String = chars.collect();
        if value.is_empty() || !value.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        count += 1;
    }
    count > 0
}

/// Check whether the accumulated data is a complete escape sequence.
fn is_complete_sequence(data: &str) -> Completeness {
    if !data.starts_with(ESC) {
        return Completeness::NotEscape;
    }
    if data.chars().count() == 1 {
        return Completeness::Incomplete;
    }

    let after_esc = &data[1..];
    if after_esc.starts_with('[') {
        // Old-style mouse: ESC [ M plus three bytes.
        if after_esc.starts_with("[M") {
            return if data.len() >= 6 {
                Completeness::Complete
            } else {
                Completeness::Incomplete
            };
        }
        return is_complete_csi(data);
    }
    if after_esc.starts_with(']') {
        return delimited_by(data, "]", true);
    }
    if after_esc.starts_with('P') {
        return delimited_by(data, "P", false);
    }
    if after_esc.starts_with('_') {
        return delimited_by(data, "_", false);
    }
    if after_esc.starts_with('O') {
        // SS3: ESC O plus one character.
        return if after_esc.chars().count() >= 2 {
            Completeness::Complete
        } else {
            Completeness::Incomplete
        };
    }
    // Meta key: ESC plus a single character. Unknown sequences count as complete.
    Completeness::Complete
}

/// OSC ends with ST or BEL; DCS and APC end with ST only.
fn delimited_by(data: &str, _kind: &str, bel_terminates: bool) -> Completeness {
    if data.ends_with("\x1b\\") || (bel_terminates && data.ends_with('\x07')) {
        Completeness::Complete
    } else {
        Completeness::Incomplete
    }
}

/// CSI ends at a final byte in 0x40..=0x7e, with extra care for SGR mouse reports.
fn is_complete_csi(data: &str) -> Completeness {
    if !data.starts_with("\x1b[") {
        return Completeness::Complete;
    }
    if data.len() < 3 {
        return Completeness::Incomplete;
    }

    let payload = &data[2..];
    let Some(last) = payload.chars().last() else {
        return Completeness::Incomplete;
    };
    if !('\u{40}'..='\u{7e}').contains(&last) {
        return Completeness::Incomplete;
    }

    // `ESC[<B;X;Ym` and `M` variants must carry exactly three numeric fields.
    if payload.starts_with('<') {
        if sgr_mouse_fields(payload).is_some() {
            return Completeness::Complete;
        }
        return Completeness::Incomplete;
    }

    Completeness::Complete
}

/// Check an SGR mouse payload of the form `<digits;digits;digits[Mm]`.
///
/// Exactly three fields, matching the original's `^<\d+;\d+;\d+[Mm]$`.
fn sgr_mouse_fields(payload: &str) -> Option<()> {
    let body = payload.strip_prefix('<')?;
    let body = body.strip_suffix('M').or_else(|| body.strip_suffix('m'))?;
    let fields: Vec<&str> = body.split(';').collect();
    if fields.len() != 3 {
        return None;
    }
    if fields
        .iter()
        .all(|field| !field.is_empty() && field.chars().all(|c| c.is_ascii_digit()))
    {
        Some(())
    } else {
        None
    }
}

/// The code point a Kitty CSI-u sequence encodes for an unmodified printable key.
fn unmodified_kitty_printable_codepoint(sequence: &str) -> Option<u32> {
    let body = sequence.strip_prefix("\x1b[")?.strip_suffix('u')?;
    // `\d+(:\d*)?(:\d+)?`
    let first = body.split(':').next()?;
    if first.is_empty() || !first.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let codepoint = first.parse::<u32>().ok()?;
    if codepoint >= 32 {
        Some(codepoint)
    } else {
        None
    }
}

/// Result of splitting a buffer into complete sequences plus what is left over.
struct Split {
    sequences: Vec<String>,
    remainder: String,
}

/// Split an accumulated buffer into complete sequences.
fn extract_complete_sequences(buffer: &str) -> Split {
    let mut sequences = Vec::new();
    let mut pos = 0usize;

    while pos < buffer.len() {
        let remaining = &buffer[pos..];

        if !remaining.starts_with(ESC) {
            // Not an escape sequence: emit one character.
            let ch = remaining.chars().next().expect("non-empty");
            sequences.push(ch.to_string());
            pos += ch.len_utf8();
            continue;
        }

        let terminal_reply = is_control_string(remaining) && has_terminal_reply_header(remaining);
        let mut seq_end = 1usize;
        let mut aborted = false;

        while seq_end <= remaining.len() {
            if !remaining.is_char_boundary(seq_end) {
                seq_end += 1;
                continue;
            }
            let candidate = &remaining[..seq_end];

            if terminal_reply && seq_end > 2 {
                if let Some(previous) = candidate.chars().last() {
                    // CAN and SUB cancel the delimited string, not later keyboard input.
                    if previous == '\u{18}' || previous == '\u{1a}' {
                        pos += seq_end;
                        aborted = true;
                        break;
                    }
                    if previous == ESC && seq_end < remaining.len() {
                        let next = remaining[seq_end..].chars().next();
                        if next != Some('\\') {
                            // A new sequence aborts an unterminated reply; keep the trailing ESC
                            // buffered so it can still turn out to be ST.
                            pos += seq_end - 1;
                            aborted = true;
                            break;
                        }
                    }
                }
            }

            match is_complete_sequence(candidate) {
                Completeness::Complete => {
                    // WezTerm with the Kitty keyboard protocol sends Escape press as a raw ESC and
                    // its release as a CSI-u sequence, arriving as `\x1b\x1b[27;...u`. `\x1b\x1b`
                    // would otherwise be consumed as a meta key, leaving `[27;...u` to be typed as
                    // text, so when a new sequence starts right after it only the first ESC is
                    // emitted.
                    if candidate == "\x1b\x1b" {
                        let next = remaining[seq_end..].chars().next();
                        if matches!(
                            next,
                            Some('[') | Some(']') | Some('O') | Some('P') | Some('_')
                        ) {
                            sequences.push(ESC.to_string());
                            pos += 1;
                            aborted = true;
                            break;
                        }
                    }
                    sequences.push(candidate.to_string());
                    pos += seq_end;
                    aborted = true;
                    break;
                }
                Completeness::Incomplete => seq_end += 1,
                Completeness::NotEscape => {
                    sequences.push(candidate.to_string());
                    pos += seq_end;
                    aborted = true;
                    break;
                }
            }
        }

        if !aborted && seq_end > remaining.len() {
            return Split {
                sequences,
                remainder: remaining.to_string(),
            };
        }
        if !aborted {
            // The scan ran out of characters without resolving the sequence.
            return Split {
                sequences,
                remainder: remaining.to_string(),
            };
        }
    }

    Split {
        sequences,
        remainder: String::new(),
    }
}

/// Reassemble complete input sequences from partial stdin chunks.
pub struct StdinBuffer {
    buffer: String,
    sequence_timeout_ms: u64,
    escape_timeout_ms: u64,
    paste_mode: bool,
    paste_buffer: String,
    /// Tail of the paste so far, so an end marker split across chunks is still found.
    paste_tail: String,
    pending_kitty_printable_codepoint: Option<u32>,
}

impl Default for StdinBuffer {
    fn default() -> Self {
        Self::with_timeouts(DEFAULT_SEQUENCE_TIMEOUT_MS, DEFAULT_ESCAPE_TIMEOUT_MS)
    }
}

impl StdinBuffer {
    /// A buffer with default timeouts.
    pub fn new() -> Self {
        Self::default()
    }

    /// A buffer with explicit timeouts, e.g. a longer escape timeout over a high-latency SSH link.
    pub fn with_timeouts(sequence_timeout_ms: u64, escape_timeout_ms: u64) -> Self {
        Self {
            buffer: String::new(),
            sequence_timeout_ms,
            escape_timeout_ms,
            paste_mode: false,
            paste_buffer: String::new(),
            paste_tail: String::new(),
            pending_kitty_printable_codepoint: None,
        }
    }

    /// Feed raw input, returning every sequence that became complete.
    pub fn process(&mut self, data: &str) -> Vec<StdinEvent> {
        let mut events = Vec::new();
        self.process_into(data, &mut events);
        events
    }

    fn process_into(&mut self, data: &str, events: &mut Vec<StdinEvent>) {
        if data.is_empty() && self.buffer.is_empty() {
            self.emit_data_sequence(String::new(), events);
            return;
        }

        self.buffer.push_str(data);

        if self.paste_mode {
            // Search only the new text, so a large paste arriving in many chunks is not rescanned.
            let searched = format!("{}{}", self.paste_tail, self.buffer);
            let found = searched.find(BRACKETED_PASTE_END);
            let end_index =
                found.map(|offset| self.paste_buffer.len() - self.paste_tail.len() + offset);
            self.paste_buffer.push_str(&self.buffer);
            self.paste_tail = tail_chars(&searched, BRACKETED_PASTE_END.chars().count() - 1);
            self.buffer.clear();

            if let Some(end_index) = end_index {
                let pasted = self.paste_buffer[..end_index].to_string();
                let remaining =
                    self.paste_buffer[end_index + BRACKETED_PASTE_END.len()..].to_string();
                self.end_paste();
                events.push(StdinEvent::Paste(pasted));
                if !remaining.is_empty() {
                    self.process_into(&remaining, events);
                }
            }
            return;
        }

        if let Some(start_index) = self.buffer.find(BRACKETED_PASTE_START) {
            if start_index > 0 {
                let before = self.buffer[..start_index].to_string();
                for sequence in extract_complete_sequences(&before).sequences {
                    self.emit_data_sequence(sequence, events);
                }
            }

            self.pending_kitty_printable_codepoint = None;
            let after_marker = self.buffer[start_index + BRACKETED_PASTE_START.len()..].to_string();
            self.paste_mode = true;
            self.paste_buffer = after_marker;
            self.paste_tail =
                tail_chars(&self.paste_buffer, BRACKETED_PASTE_END.chars().count() - 1);
            self.buffer.clear();

            if let Some(end_index) = self.paste_buffer.find(BRACKETED_PASTE_END) {
                let pasted = self.paste_buffer[..end_index].to_string();
                let remaining =
                    self.paste_buffer[end_index + BRACKETED_PASTE_END.len()..].to_string();
                self.end_paste();
                events.push(StdinEvent::Paste(pasted));
                if !remaining.is_empty() {
                    self.process_into(&remaining, events);
                }
            }
            return;
        }

        let split = extract_complete_sequences(&self.buffer);
        self.buffer = split.remainder;
        for sequence in split.sequences {
            self.emit_data_sequence(sequence, events);
        }
    }

    fn end_paste(&mut self) {
        self.paste_mode = false;
        self.paste_buffer.clear();
        self.paste_tail.clear();
        self.pending_kitty_printable_codepoint = None;
    }

    /// Emit one sequence, dropping the raw character that follows a Kitty printable key press.
    ///
    /// Under the Kitty protocol a printable key arrives twice: once as `ESC[<cp>u` and once as the
    /// raw character. The raw copy is suppressed here.
    fn emit_data_sequence(&mut self, sequence: String, events: &mut Vec<StdinEvent>) {
        let raw_codepoint = if sequence.chars().count() == 1 {
            sequence.chars().next().map(u32::from)
        } else {
            None
        };
        if raw_codepoint.is_some() && raw_codepoint == self.pending_kitty_printable_codepoint {
            self.pending_kitty_printable_codepoint = None;
            return;
        }

        self.pending_kitty_printable_codepoint = unmodified_kitty_printable_codepoint(&sequence);
        events.push(StdinEvent::Data(sequence));
    }

    /// The configured escape window, for the deadline a lone ESC is released on.
    ///
    /// Distinct from [`Self::timeout_ms`], which answers "how long until whatever is pending is
    /// released" and is `None` when nothing is pending.
    pub fn escape_timeout(&self) -> u64 {
        self.escape_timeout_ms
    }

    /// The configured sequence window, for every other partial sequence.
    pub fn sequence_timeout(&self) -> u64 {
        self.sequence_timeout_ms
    }

    /// How long the caller should wait before calling [`Self::flush`].
    ///
    /// `None` means the buffer is empty or holds a recognised terminal reply header; the latter must
    /// wait for its terminator rather than being flushed into keystrokes.
    pub fn timeout_ms(&self) -> Option<u64> {
        if self.buffer.is_empty() {
            return None;
        }
        if has_terminal_reply_header(&self.buffer) {
            return None;
        }
        Some(if self.buffer == "\x1b" {
            self.escape_timeout_ms
        } else {
            self.sequence_timeout_ms
        })
    }

    /// Flush whatever is buffered, returning it as sequences.
    ///
    /// A buffered control string is split so an incomplete `ESC ]` becomes the Alt+] keystroke it
    /// probably was, with its tail reparsed rather than swallowed.
    pub fn flush(&mut self) -> Vec<StdinEvent> {
        if self.buffer.is_empty() {
            return Vec::new();
        }
        let buffered = std::mem::take(&mut self.buffer);
        self.pending_kitty_printable_codepoint = None;

        let mut events = Vec::new();
        if buffered.chars().count() > 2 && is_control_string(&buffered) {
            // Recover the Alt key, then reparse the tail so batched text, Enter and control keys
            // are not swallowed as one event.
            let mut chars = buffered.chars();
            let alt: String = chars.by_ref().take(2).collect();
            let tail: String = chars.collect();
            self.emit_data_sequence(alt, &mut events);
            let mut tail_events = Vec::new();
            self.process_into(&tail, &mut tail_events);
            events.extend(tail_events);
            events.extend(self.flush());
        } else {
            self.emit_data_sequence(buffered, &mut events);
        }
        events
    }

    /// Discard all buffered state.
    pub fn clear(&mut self) {
        self.buffer.clear();
        self.end_paste();
    }

    /// The currently buffered, incomplete input.
    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    /// Whether a bracketed paste is in progress.
    pub fn in_paste(&self) -> bool {
        self.paste_mode
    }
}

/// The last `count` characters of `text`.
fn tail_chars(text: &str, count: usize) -> String {
    let total = text.chars().count();
    text.chars().skip(total.saturating_sub(count)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(sequence: &str) -> StdinEvent {
        StdinEvent::Data(sequence.to_string())
    }

    #[test]
    fn plain_characters_are_emitted_one_at_a_time() {
        let mut buffer = StdinBuffer::new();
        assert_eq!(buffer.process("abc"), vec![data("a"), data("b"), data("c")]);
    }

    #[test]
    fn split_mouse_report_is_reassembled() {
        let mut buffer = StdinBuffer::new();
        assert!(buffer.process("\x1b").is_empty());
        assert!(buffer.process("[<35").is_empty());
        assert_eq!(buffer.process(";20;5m"), vec![data("\x1b[<35;20;5m")]);
    }

    #[test]
    fn lone_escape_uses_the_escape_timeout() {
        let mut buffer = StdinBuffer::new();
        buffer.process("\x1b");
        assert_eq!(buffer.timeout_ms(), Some(DEFAULT_ESCAPE_TIMEOUT_MS));
    }

    #[test]
    fn partial_csi_uses_the_sequence_timeout() {
        let mut buffer = StdinBuffer::new();
        buffer.process("\x1b[");
        assert_eq!(buffer.timeout_ms(), Some(DEFAULT_SEQUENCE_TIMEOUT_MS));
        assert!(buffer.process("A").len() == 1);
        assert_eq!(buffer.timeout_ms(), None);
    }

    #[test]
    fn terminal_reply_header_waits_for_its_terminator() {
        let mut buffer = StdinBuffer::new();
        buffer.process("\x1b]11;?");
        // Held instead of flushed, so a delayed reply cannot become keystrokes.
        assert_eq!(buffer.timeout_ms(), None);
        assert_eq!(buffer.process("\x07"), vec![data("\x1b]11;?\x07")]);
    }

    #[test]
    fn bracketed_paste_is_emitted_as_paste_content() {
        let mut buffer = StdinBuffer::new();
        let events = buffer.process("\x1b[200~hello\nworld\x1b[201~");
        assert_eq!(events, vec![StdinEvent::Paste("hello\nworld".to_string())]);
    }

    #[test]
    fn paste_split_across_chunks_is_reassembled() {
        let mut buffer = StdinBuffer::new();
        assert!(buffer.process("\x1b[200~abc").is_empty());
        assert!(buffer.in_paste());
        let events = buffer.process("def\x1b[201~");
        assert_eq!(events, vec![StdinEvent::Paste("abcdef".to_string())]);
        assert!(!buffer.in_paste());
    }

    #[test]
    fn text_after_a_paste_is_still_parsed() {
        let mut buffer = StdinBuffer::new();
        let events = buffer.process("\x1b[200~x\x1b[201~y");
        assert_eq!(events, vec![StdinEvent::Paste("x".to_string()), data("y")]);
    }

    #[test]
    fn kitty_printable_duplicate_is_suppressed() {
        let mut buffer = StdinBuffer::new();
        // Under the Kitty protocol the same key arrives as CSI-u first, then as the raw character.
        assert_eq!(buffer.process("\x1b[97u"), vec![data("\x1b[97u")]);
        assert!(buffer.process("a").is_empty());
    }

    #[test]
    fn double_escape_before_a_new_sequence_keeps_only_the_first() {
        let mut buffer = StdinBuffer::new();
        let events = buffer.process("\x1b\x1b[27;2;13u");
        assert_eq!(events, vec![data("\x1b"), data("\x1b[27;2;13u")]);
    }

    #[test]
    fn flush_splits_an_unterminated_control_string() {
        let mut buffer = StdinBuffer::new();
        buffer.process("\x1b]xyz");
        let events = buffer.flush();
        // The Alt+] keystroke is recovered and the tail reparsed as text.
        assert_eq!(events[0], data("\x1b]"));
        assert_eq!(events.len(), 4);
    }

    #[test]
    fn clear_drops_buffered_input_and_paste_state() {
        let mut buffer = StdinBuffer::new();
        buffer.process("\x1b[200~abc");
        buffer.clear();
        assert!(buffer.buffer().is_empty());
        assert!(!buffer.in_paste());
    }

    #[test]
    fn sgr_mouse_needs_exactly_three_fields() {
        assert_eq!(sgr_mouse_fields("<0;1;2M"), Some(()));
        assert_eq!(sgr_mouse_fields("<0;1M"), None);
        assert_eq!(sgr_mouse_fields("<0;1;2;3m"), None);
        assert_eq!(sgr_mouse_fields("<a;1;2M"), None);
    }

    #[test]
    fn kitty_graphics_reply_header_detection() {
        // The header must be numeric pairs; `a=T` does not match the original's pattern.
        assert!(has_terminal_reply_header("\x1b_Gi=1;"));
        assert!(has_terminal_reply_header("\x1b_Gi=1,a=2;"));
        assert!(!has_terminal_reply_header("\x1b_Gi=1,a=T;"));
        assert!(!has_terminal_reply_header("\x1b_Gi=1"));
        assert!(has_terminal_reply_header("\x1b]4;1;"));
        assert!(!has_terminal_reply_header("\x1b]4;1234;"));
    }
}
