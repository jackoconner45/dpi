// The server-sent-event decoder every streaming provider shares.
//
// `utils/sse.ts` decodes a UTF-8 byte stream into events. The rules that matter to a provider are
// the framing ones, and each is reproduced:
//
//   * A line ends at LF, CRLF or a bare CR. A CR at the end of one chunk and the LF at the start of
//     the next are one terminator, so no empty line is invented.
//   * A blank line ends an event. `event` and `data` accumulate across lines; `data` lines join with
//     `"\n"`; lines starting with `:` are comments and keep their raw text only.
//   * Only the first `": "` is stripped: `data:  x` has the data value `" x"`.
//   * `end()` flushes a last event the stream ended without a blank line after, and finishes a
//     partial UTF-8 sequence the way `TextDecoder.decode()` does (an incomplete sequence is dropped).
//
// ## Why the decoder holds its own byte buffer
//
// `TextDecoder` decodes each chunk with `{ stream: true }`, which carries an incomplete multi-byte
// sequence into the next chunk. Rust has no such stateful decoder in `std`, so this decoder buffers
// the trailing bytes that cannot yet form a character and prepends them to the next chunk. The
// alternative - decoding each chunk on its own - corrupts any character that straddles a chunk
// boundary, which a real stream splits at arbitrary byte offsets.

use crate::js;

/// One server-sent event: its `event` field, its `data` lines joined by `"\n"`, and its raw lines.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerSentEvent {
    /// The `event` field, when the event had one.
    pub event: Option<String>,
    /// The `data` lines joined by `"\n"`.
    pub data: String,
    /// Every non-blank line of the event, comments included, exactly as received.
    pub raw: Vec<String>,
}

/// Incremental decoder: bytes in, complete events out.
#[derive(Debug, Default)]
pub struct SseDecoder {
    /// Bytes of an incomplete UTF-8 sequence, carried to the next chunk.
    pending_bytes: Vec<u8>,
    /// The incomplete last line.
    pending_line: String,
    /// The last text ended with CR, so a leading LF of the next text completes that CRLF.
    skip_leading_lf: bool,
    event: Option<String>,
    data: Vec<String>,
    raw: Vec<String>,
}

impl SseDecoder {
    /// A fresh decoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the next bytes and returns the events they complete.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<ServerSentEvent> {
        let text = self.decode(bytes);
        self.decode_text(&text)
    }

    /// Ends the stream and returns the remaining events.
    ///
    /// A last event the stream ended without a blank line after is flushed, which is what the
    /// original's `end()` does.
    pub fn end(&mut self) -> Vec<ServerSentEvent> {
        // A trailing incomplete sequence is dropped: the body ended, so no character can follow.
        self.pending_bytes.clear();
        let mut events = Vec::new();
        if !self.pending_line.is_empty() {
            let line = std::mem::take(&mut self.pending_line);
            if let Some(event) = self.decode_line(&line) {
                events.push(event);
            }
        }
        self.skip_leading_lf = false;
        if let Some(event) = self.flush() {
            events.push(event);
        }
        events
    }

    /// Whether the decoder has buffered anything.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.pending_line.is_empty()
            || !self.pending_bytes.is_empty()
            || self.event.is_some()
            || !self.data.is_empty()
    }

    /// Decodes as much of `bytes` as forms whole characters, carrying a trailing partial sequence.
    fn decode(&mut self, bytes: &[u8]) -> String {
        let mut buffer = std::mem::take(&mut self.pending_bytes);
        buffer.extend_from_slice(bytes);
        match std::str::from_utf8(&buffer) {
            Ok(text) => text.to_string(),
            Err(error) => {
                let valid = error.valid_up_to();
                let mut text = String::from_utf8_lossy(&buffer[..valid]).into_owned();
                let rest = &buffer[valid..];
                // An incomplete trailing character is carried; genuinely invalid bytes are replaced
                // once, because the original's `TextDecoder` is non-fatal and emits U+FFFD.
                let incomplete = rest.len() < 4
                    && !rest.is_empty()
                    && std::str::from_utf8(rest).is_err()
                    && is_prefix_of_a_character(rest);
                if incomplete {
                    self.pending_bytes = rest.to_vec();
                } else {
                    text.push_str(&String::from_utf8_lossy(rest));
                }
                text
            }
        }
    }

    fn decode_text(&mut self, text: &str) -> Vec<ServerSentEvent> {
        let mut events = Vec::new();
        let mut start = if self.skip_leading_lf && text.starts_with('\n') {
            1
        } else {
            0
        };
        if !text.is_empty() {
            self.skip_leading_lf = false;
        }
        let chars: Vec<char> = text.chars().collect();
        let mut index = start;
        while index < chars.len() {
            let character = chars[index];
            if character != '\r' && character != '\n' {
                index += 1;
                continue;
            }
            let slice: String = chars[start..index].iter().collect();
            let line = std::mem::take(&mut self.pending_line) + &slice;
            if let Some(event) = self.decode_line(&line) {
                events.push(event);
            }
            if character == '\r' {
                if index + 1 == chars.len() {
                    self.skip_leading_lf = true;
                } else if chars[index + 1] == '\n' {
                    index += 1;
                }
            }
            index += 1;
            start = index;
        }
        let rest: String = chars[start..].iter().collect();
        self.pending_line.push_str(&rest);
        events
    }

    fn decode_line(&mut self, line: &str) -> Option<ServerSentEvent> {
        if line.is_empty() {
            return self.flush();
        }
        self.raw.push(line.to_string());
        if line.starts_with(':') {
            return None;
        }
        let (field, mut value) = match line.find(':') {
            Some(colon) => (&line[..colon], &line[colon + 1..]),
            None => (line, ""),
        };
        if let Some(stripped) = value.strip_prefix(' ') {
            value = stripped;
        }
        if field == "event" {
            self.event = Some(value.to_string());
        } else if field == "data" {
            self.data.push(value.to_string());
        }
        None
    }

    fn flush(&mut self) -> Option<ServerSentEvent> {
        if self.event.is_none() && self.data.is_empty() {
            self.event = None;
            self.raw.clear();
            return None;
        }
        Some(ServerSentEvent {
            event: self.event.take(),
            data: std::mem::take(&mut self.data).join("\n"),
            raw: std::mem::take(&mut self.raw),
        })
    }
}

/// Whether `bytes` is the start of a multi-byte UTF-8 sequence, which a later chunk completes.
fn is_prefix_of_a_character(bytes: &[u8]) -> bool {
    let Some(&first) = bytes.first() else {
        return false;
    };
    let (expected, mut available) = match first {
        0x00..=0x7f => (1, 0),
        0xc2..=0xdf => (2, 1),
        0xe0..=0xef => (3, 2),
        0xf0..=0xf4 => (4, 3),
        _ => return false,
    };
    available = available.min(bytes.len().saturating_sub(1));
    // Every continuation byte present so far must be `10xxxxxx`; a wrong one is genuinely invalid.
    bytes[1..=available].iter().all(|byte| byte & 0xc0 == 0x80) && expected > bytes.len()
}

/// The `trim()` a provider applies to an event's data before parsing it.
#[must_use]
pub fn trim_data(data: &str) -> &str {
    js::trim(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(decoder: &mut SseDecoder, chunks: &[&str]) -> Vec<ServerSentEvent> {
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(decoder.push(chunk.as_bytes()));
        }
        events.extend(decoder.end());
        events
    }

    #[test]
    fn a_blank_line_ends_an_event_and_data_lines_join() {
        let mut decoder = SseDecoder::new();
        let events = all(&mut decoder, &["event: a\ndata: one\ndata: two\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("a"));
        assert_eq!(events[0].data, "one\ntwo");
        assert_eq!(events[0].raw, vec!["event: a", "data: one", "data: two"]);
    }

    #[test]
    fn a_crlf_split_across_chunks_is_one_terminator() {
        let mut decoder = SseDecoder::new();
        let events = all(&mut decoder, &["data: x\r", "\ndata: y\r\n\r\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "x\ny");
    }

    #[test]
    fn a_comment_is_recorded_raw_and_contributes_no_data() {
        let mut decoder = SseDecoder::new();
        let events = all(&mut decoder, &[": keepalive\ndata: x\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "x");
        assert_eq!(events[0].raw, vec![": keepalive", "data: x"]);
    }

    #[test]
    fn only_the_first_space_is_stripped() {
        let mut decoder = SseDecoder::new();
        let events = all(&mut decoder, &["data:  two\n\n"]);
        assert_eq!(events[0].data, " two");
    }

    #[test]
    fn a_last_event_without_a_blank_line_is_flushed() {
        let mut decoder = SseDecoder::new();
        let events = all(&mut decoder, &["data: [DONE]"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "[DONE]");
    }

    #[test]
    fn a_multibyte_character_split_across_chunks_survives() {
        let mut decoder = SseDecoder::new();
        let bytes = "data: héllo\n\n".as_bytes();
        // Split inside the two-byte `é`.
        let mut events = decoder.push(&bytes[..7]);
        events.extend(decoder.push(&bytes[7..]));
        events.extend(decoder.end());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "héllo");
    }

    #[test]
    fn a_field_without_a_colon_is_a_name_with_an_empty_value() {
        let mut decoder = SseDecoder::new();
        let events = all(&mut decoder, &["data\n\n"]);
        assert_eq!(events[0].data, "");
        assert_eq!(events[0].raw, vec!["data"]);
    }

    #[test]
    fn invalid_bytes_become_one_replacement_character() {
        let mut decoder = SseDecoder::new();
        let mut bytes = b"data: ".to_vec();
        bytes.push(0xff);
        bytes.extend_from_slice(b"\n\n");
        let events = decoder.push(&bytes);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "\u{FFFD}");
    }
}
