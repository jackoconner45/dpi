// ANSI/OSC/APC escape sequence scanning and the SGR state tracker.
//
// Ported from packages/tui/src/utils.ts. The scan rules are deliberately narrow: the original only
// recognises CSI sequences ending in m/G/K/H/J and OSC/APC sequences ending in BEL or ST, because
// those are the only sequences it ever emits or measures.

use crate::width::grapheme_width;
use std::fmt::Write as _;

/// ANSI escape sequence starting at a byte offset, and its length in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnsiCode<'a> {
    pub code: &'a str,
    pub len: usize,
}

/// Length in bytes of the ANSI/OSC/APC sequence at `pos`, or 0 when there is none.
///
/// Mirrors `ansiCodeLength`: a bare ESC is not a sequence, and an unterminated CSI or OSC is not
/// either, which is what keeps a lone ESC treated as visible text.
pub fn ansi_code_len(bytes: &[u8], pos: usize) -> usize {
    if pos >= bytes.len() || bytes[pos] != 0x1b {
        return 0;
    }

    match bytes.get(pos + 1) {
        // CSI: ESC [ ... m/G/K/H/J
        Some(b'[') => {
            for (offset, &byte) in bytes.iter().enumerate().skip(pos + 2) {
                if matches!(byte, 0x6d | 0x47 | 0x4b | 0x48 | 0x4a) {
                    return offset + 1 - pos;
                }
            }
            0
        }
        // OSC (ESC ]) and APC (ESC _), both terminated by BEL or ST (ESC \).
        Some(b']') | Some(b'_') => {
            let mut index = pos + 2;
            while index < bytes.len() {
                if bytes[index] == 0x07 {
                    return index + 1 - pos;
                }
                if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'\\') {
                    return index + 2 - pos;
                }
                index += 1;
            }
            0
        }
        _ => 0,
    }
}

/// The ANSI sequence starting at `pos`, or `None` when there is none.
pub fn extract_ansi_code(text: &str, pos: usize) -> Option<AnsiCode<'_>> {
    let len = ansi_code_len(text.as_bytes(), pos);
    if len == 0 {
        return None;
    }
    // Sequence boundaries fall on ASCII bytes, so slicing cannot split a code point.
    Some(AnsiCode {
        code: &text[pos..pos + len],
        len,
    })
}

/// Whether the text contains an ESC byte at all, the guard every scanner uses.
pub fn has_escape(text: &str) -> bool {
    text.as_bytes().contains(&0x1b)
}

/// Remove ANSI, OSC and APC sequences while keeping visible text.
pub fn strip_terminal_sequences(text: &str) -> String {
    if !has_escape(text) {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let len = ansi_code_len(bytes, i);
        if len > 0 {
            i += len;
            continue;
        }
        let ch = text[i..]
            .chars()
            .next()
            .expect("index is at a char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Keep only the ANSI sequences of a text, dropping all visible characters.
///
/// Wrapping uses this to keep the styling codes of a dropped whitespace token on the line where the
/// styled run ends, instead of re-opening that style on the next line.
pub fn extract_ansi_codes(text: &str) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < text.len() {
        let Some(ansi) = extract_ansi_code(text, i) else {
            i += text[i..].chars().next().map_or(1, char::len_utf8);
            continue;
        };
        out.push_str(ansi.code);
        i += ansi.len;
    }
    out
}

/// Active OSC 8 hyperlink, kept as its parts so it can be reopened with the original terminator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveHyperlink {
    pub params: String,
    pub url: String,
    pub terminator: Osc8Terminator,
}

/// How an OSC 8 hyperlink was terminated. Some terminals only make BEL-terminated links clickable,
/// so the original keeps whichever the caller wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Osc8Terminator {
    Bel,
    St,
}

impl Osc8Terminator {
    pub fn as_str(self) -> &'static str {
        match self {
            Osc8Terminator::Bel => "\x07",
            Osc8Terminator::St => "\x1b\\",
        }
    }
}

/// Parse an OSC 8 hyperlink sequence.
///
/// `None` means "not an OSC 8 sequence at all", `Some(None)` means "a link close" (`\x1b]8;;`),
/// and `Some(Some(link))` is an open link. The three-way distinction mirrors
/// `parseOsc8Hyperlink`, whose close form must clear the active link.
pub fn parse_osc8_hyperlink(code: &str) -> Option<Option<ActiveHyperlink>> {
    let body = code.strip_prefix("\x1b]8;")?;
    let (body, terminator) = match (body.strip_suffix('\x07'), body.strip_suffix("\x1b\\")) {
        (Some(rest), _) => (rest, Osc8Terminator::Bel),
        (None, Some(rest)) => (rest, Osc8Terminator::St),
        (None, None) => return None,
    };
    let (params, url) = body.split_once(';')?;
    if url.is_empty() {
        return Some(None);
    }
    Some(Some(ActiveHyperlink {
        params: params.to_string(),
        url: url.to_string(),
        terminator,
    }))
}

fn format_osc8_hyperlink(link: &ActiveHyperlink) -> String {
    format!(
        "\x1b]8;{};{}{}",
        link.params,
        link.url,
        link.terminator.as_str()
    )
}

fn format_osc8_close(terminator: Osc8Terminator) -> String {
    format!("\x1b]8;;{}", terminator.as_str())
}

/// The close sequence for the hyperlink still open at the end of `prefix`, if any.
///
/// Truncation closes the link it cut through, so the ellipsis is not drawn as part of the link.
pub fn get_active_osc8_close(prefix: &str) -> String {
    if !prefix.contains("\x1b]8;") {
        return String::new();
    }
    let mut active: Option<Option<ActiveHyperlink>> = None;
    let mut i = 0;
    while i < prefix.len() {
        match extract_ansi_code(prefix, i) {
            Some(ansi) => {
                if let Some(parsed) = parse_osc8_hyperlink(ansi.code) {
                    active = Some(parsed);
                }
                i += ansi.len;
            }
            None => i += prefix[i..].chars().next().map_or(1, char::len_utf8),
        }
    }
    match active.flatten() {
        Some(link) => format_osc8_close(link.terminator),
        None => String::new(),
    }
}

/// Tracks the SGR attributes and hyperlink active at a point in a text, so styling survives a
/// line break: wrapping closes underline/strikethrough/hyperlinks at the end of a line and reopens
/// the active set at the start of the next.
#[derive(Debug, Clone, Default)]
pub struct AnsiCodeTracker {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    blink: bool,
    inverse: bool,
    hidden: bool,
    strikethrough: bool,
    /// Full parameter list, e.g. "31" or "38;5;240", so it can be replayed verbatim.
    fg_color: Option<String>,
    bg_color: Option<String>,
    active_hyperlink: Option<ActiveHyperlink>,
}

impl AnsiCodeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one ANSI sequence to the tracked state.
    pub fn process(&mut self, code: &str) {
        if let Some(parsed) = parse_osc8_hyperlink(code) {
            self.active_hyperlink = parsed;
            return;
        }

        let Some(rest) = code.strip_suffix('m') else {
            return;
        };
        let Some(params) = rest.strip_prefix("\x1b[") else {
            return;
        };

        if params.is_empty() || params == "0" {
            self.reset();
            return;
        }

        let parts: Vec<&str> = params.split(';').collect();
        let mut i = 0;
        while i < parts.len() {
            let Ok(code) = parts[i].parse::<i64>() else {
                i += 1;
                continue;
            };

            // 38/48 consume further parameters: 38;5;N (256 color) or 38;2;R;G;B (truecolor).
            if code == 38 || code == 48 {
                if parts.get(i + 1) == Some(&"5") && parts.get(i + 2).is_some() {
                    let color = format!("{};{};{}", parts[i], parts[i + 1], parts[i + 2]);
                    if code == 38 {
                        self.fg_color = Some(color);
                    } else {
                        self.bg_color = Some(color);
                    }
                    i += 3;
                    continue;
                }
                if parts.get(i + 1) == Some(&"2") && parts.get(i + 4).is_some() {
                    let color = format!(
                        "{};{};{};{};{}",
                        parts[i],
                        parts[i + 1],
                        parts[i + 2],
                        parts[i + 3],
                        parts[i + 4]
                    );
                    if code == 38 {
                        self.fg_color = Some(color);
                    } else {
                        self.bg_color = Some(color);
                    }
                    i += 5;
                    continue;
                }
            }

            match code {
                0 => self.reset(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                5 => self.blink = true,
                7 => self.inverse = true,
                8 => self.hidden = true,
                9 => self.strikethrough = true,
                21 => self.bold = false,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                25 => self.blink = false,
                27 => self.inverse = false,
                28 => self.hidden = false,
                29 => self.strikethrough = false,
                39 => self.fg_color = None,
                49 => self.bg_color = None,
                _ => {
                    if (30..=37).contains(&code) || (90..=97).contains(&code) {
                        self.fg_color = Some(code.to_string());
                    } else if (40..=47).contains(&code) || (100..=107).contains(&code) {
                        self.bg_color = Some(code.to_string());
                    }
                }
            }
            i += 1;
        }
    }

    fn reset(&mut self) {
        self.bold = false;
        self.dim = false;
        self.italic = false;
        self.underline = false;
        self.blink = false;
        self.inverse = false;
        self.hidden = false;
        self.strikethrough = false;
        self.fg_color = None;
        self.bg_color = None;
        // An SGR reset does not close an OSC 8 hyperlink.
    }

    /// Clear all state, including the hyperlink, so the tracker can be reused.
    pub fn clear(&mut self) {
        self.reset();
        self.active_hyperlink = None;
    }

    /// The SGR sequence that reproduces the current state, plus any active hyperlink.
    pub fn active_codes(&self) -> String {
        let mut codes: Vec<&str> = Vec::with_capacity(10);
        if self.bold {
            codes.push("1");
        }
        if self.dim {
            codes.push("2");
        }
        if self.italic {
            codes.push("3");
        }
        if self.underline {
            codes.push("4");
        }
        if self.blink {
            codes.push("5");
        }
        if self.inverse {
            codes.push("7");
        }
        if self.hidden {
            codes.push("8");
        }
        if self.strikethrough {
            codes.push("9");
        }
        if let Some(fg) = &self.fg_color {
            codes.push(fg);
        }
        if let Some(bg) = &self.bg_color {
            codes.push(bg);
        }

        let mut result = if codes.is_empty() {
            String::new()
        } else {
            format!("\x1b[{}m", codes.join(";"))
        };
        if let Some(link) = &self.active_hyperlink {
            result.push_str(&format_osc8_hyperlink(link));
        }
        result
    }

    /// Only the background, for re-applying a background across a padded line.
    pub fn active_background_code(&self) -> String {
        match &self.bg_color {
            Some(bg) => format!("\x1b[{bg}m"),
            None => String::new(),
        }
    }

    pub fn has_active_codes(&self) -> bool {
        self.bold
            || self.dim
            || self.italic
            || self.underline
            || self.blink
            || self.inverse
            || self.hidden
            || self.strikethrough
            || self.fg_color.is_some()
            || self.bg_color.is_some()
            || self.active_hyperlink.is_some()
    }

    /// Resets to write at the end of a wrapped line. Underline and strikethrough must be closed so
    /// they cannot bleed into padding, and an open hyperlink is closed to be reopened next line.
    pub fn line_end_reset(&self) -> String {
        let mut result = String::new();
        if self.underline {
            result.push_str("\x1b[24m");
        }
        if self.strikethrough {
            result.push_str("\x1b[29m");
        }
        if let Some(link) = &self.active_hyperlink {
            result.push_str(&format_osc8_close(link.terminator));
        }
        result
    }
}

/// Feed every ANSI sequence in `text` to the tracker.
pub fn update_tracker_from_text(text: &str, tracker: &mut AnsiCodeTracker) {
    let mut i = 0;
    while i < text.len() {
        match extract_ansi_code(text, i) {
            Some(ansi) => {
                tracker.process(ansi.code);
                i += ansi.len;
            }
            None => i += text[i..].chars().next().map_or(1, char::len_utf8),
        }
    }
}

/// Only the background colour active at the end of an ANSI-styled text.
pub fn get_active_background_ansi(text: &str) -> String {
    let mut tracker = AnsiCodeTracker::new();
    update_tracker_from_text(text, &mut tracker);
    tracker.active_background_code()
}

/// OSC 8 hyperlink covering a visible column, or `None` when that column is unlinked.
pub fn get_osc8_link_at_column(line: &str, column: usize) -> Option<String> {
    let mut active: Option<String> = None;
    let mut current_col = 0usize;
    let mut i = 0;
    while i < line.len() {
        if let Some(ansi) = extract_ansi_code(line, i) {
            if let Some(Some(link)) = parse_osc8_hyperlink(ansi.code) {
                active = Some(link.url);
            } else if let Some(None) = parse_osc8_hyperlink(ansi.code) {
                active = None;
            }
            i += ansi.len;
            continue;
        }

        let text_end = next_code_index(line, i);
        for segment in
            unicode_segmentation::UnicodeSegmentation::graphemes(&line[i..text_end], true)
        {
            let width = if segment == "\t" {
                3
            } else {
                grapheme_width(segment)
            };
            if column >= current_col && column < current_col + width {
                return active;
            }
            current_col += width;
        }
        i = text_end;
    }
    None
}

/// Byte index of the next ANSI sequence at or after `from`, else `text.len()`.
pub fn next_code_index(text: &str, from: usize) -> usize {
    let bytes = text.as_bytes();
    let mut index = from;
    while index < text.len() {
        if bytes[index] == 0x1b && ansi_code_len(bytes, index) > 0 {
            return index;
        }
        index += text[index..].chars().next().map_or(1, char::len_utf8);
    }
    text.len()
}

/// Write a hyperlink open sequence.
pub fn hyperlink(url: &str, text: &str) -> String {
    let mut out = String::with_capacity(url.len() + text.len() + 8);
    let _ = write!(out, "\x1b]8;;{url}\x07{text}\x1b]8;;\x07");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csi_sequences_stop_at_their_final_byte() {
        assert_eq!(ansi_code_len(b"\x1b[31m", 0), 5);
        assert_eq!(ansi_code_len(b"\x1b[2K", 0), 4);
        assert_eq!(
            ansi_code_len(b"\x1b[?2026h", 0),
            0,
            "h is not a supported final byte"
        );
    }

    #[test]
    fn osc_and_apc_end_at_bel_or_st() {
        assert_eq!(ansi_code_len(b"\x1b]8;;http://a\x07", 0), 14);
        assert_eq!(ansi_code_len(b"\x1b]8;;http://a\x1b\\", 0), 15);
        assert_eq!(ansi_code_len(b"\x1b_pi:c\x07", 0), 7);
        assert_eq!(ansi_code_len(b"\x1b]8;;unterminated", 0), 0);
    }

    #[test]
    fn lone_escape_is_visible_text() {
        assert_eq!(extract_ansi_code("a\x1bZ", 1), None);
    }

    #[test]
    fn tracker_reports_active_attributes_in_order() {
        let mut tracker = AnsiCodeTracker::new();
        tracker.process("\x1b[1;4;38;5;240m");
        assert_eq!(tracker.active_codes(), "\x1b[1;4;38;5;240m");
        assert_eq!(tracker.line_end_reset(), "\x1b[24m");
    }

    #[test]
    fn truecolor_survives_as_five_parameters() {
        let mut tracker = AnsiCodeTracker::new();
        tracker.process("\x1b[38;2;1;2;3m");
        assert_eq!(tracker.active_codes(), "\x1b[38;2;1;2;3m");
    }

    #[test]
    fn sgr_reset_keeps_hyperlink_open() {
        let mut tracker = AnsiCodeTracker::new();
        tracker.process("\x1b]8;;http://example.test\x07");
        tracker.process("\x1b[0m");
        assert_eq!(tracker.active_codes(), "\x1b]8;;http://example.test\x07");
        assert_eq!(tracker.line_end_reset(), "\x1b]8;;\x07");
    }

    #[test]
    fn hyperlink_close_clears_state() {
        let mut tracker = AnsiCodeTracker::new();
        tracker.process("\x1b]8;;http://example.test\x07");
        tracker.process("\x1b]8;;\x07");
        assert_eq!(tracker.active_codes(), "");
        assert!(!tracker.has_active_codes());
    }

    #[test]
    fn strip_keeps_visible_text_only() {
        assert_eq!(strip_terminal_sequences("a\x1b[31mb\x1b[0mc"), "abc");
        assert_eq!(strip_terminal_sequences("\x1b]8;;u\x07x\x1b]8;;\x07"), "x");
    }

    #[test]
    fn extract_ansi_codes_keeps_only_sequences() {
        assert_eq!(extract_ansi_codes("a\x1b[31mb\x1b[0m"), "\x1b[31m\x1b[0m");
    }
}
