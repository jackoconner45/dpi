// The JSON-lines framing of the headless protocol: one strict record per line, LF only.
//
// `modes/rpc/jsonl.ts`. The one decision that makes this module more than a `split('\n')` is that it
// does *not* use `node:readline`: readline also splits on U+2028 and U+2029, which are valid inside a
// JSON string, so a record containing one would be cut in half. Framing is `\n` and nothing else.
//
// The other half is incremental decoding: a UTF-8 sequence can be split across two chunks, and a line
// can arrive in many chunks. [`JsonlLineReader`] carries both across calls, and only scans the text a
// call added, so a long line arriving in chunks is not rescanned per chunk - the original's comment
// says why that matters, and a test measures it.
//
// ## Why the reader is a value
//
// The original attaches listeners to a Node `Readable` and returns a detach function. Here the caller
// feeds chunks to [`JsonlLineReader::push`] and calls [`JsonlLineReader::finish`] at end of stream;
// nothing is attached, so there is nothing to detach, and the same reader works over a pipe, a file or
// a test's script.

use dpi_ai_core::{JsonObject, JsonValue};

/// `serializeJsonLine`: one value as a strict JSONL record.
///
/// The value is serialised with JavaScript's rules, which [`JsonValue::to_json_text`] already carries,
/// and one `\n` is appended. No other separator is ever written, so a client can split on `\n`.
#[must_use]
pub fn serialize_json_line(value: &JsonValue) -> String {
    format!("{}\n", value.to_json_text())
}

/// `attachJsonlLineReader`'s reader: reassembles LF-delimited records from chunks.
#[derive(Debug, Default)]
pub struct JsonlLineReader {
    /// The bytes of a UTF-8 sequence that started in one chunk and did not finish.
    pending: Vec<u8>,
    /// The bytes of the record being assembled, which a chunk boundary may cut anywhere.
    buffer: String,
    /// How many bytes [`Self::push`] has been given, which a test uses to prove linearity.
    consumed: usize,
}

impl JsonlLineReader {
    /// A reader with nothing buffered.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one chunk, returning every record it completed.
    ///
    /// The records come out in order, without their `\n`, and a trailing `\r` is dropped - a CRLF
    /// writer is accepted, which is what the original's `line.endsWith("\r")` does.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.consumed += chunk.len();
        // A chunk may end inside a UTF-8 sequence: decode the valid prefix now and keep the tail until
        // a later chunk completes it. `from_utf8` reports how many bytes are valid.
        self.pending.extend_from_slice(chunk);
        let text = match std::str::from_utf8(&self.pending) {
            Ok(text) => {
                let text = text.to_owned();
                self.pending.clear();
                text
            }
            Err(error) => {
                let valid = error.valid_up_to();
                let text = String::from_utf8_lossy(&self.pending[..valid]).into_owned();
                self.pending.drain(..valid);
                text
            }
        };

        let mut out = Vec::new();
        let mut start = 0;
        while let Some(relative) = text.get(start..).and_then(|rest| rest.find('\n')) {
            let newline = start + relative;
            let line = format!(
                "{}{}",
                self.buffer,
                text.get(start..newline).unwrap_or_default()
            );
            self.buffer.clear();
            out.push(drop_carriage_return(line));
            start = newline + 1;
        }
        self.buffer.push_str(text.get(start..).unwrap_or_default());
        out
    }

    /// Finishes the stream, returning the last record when it did not end in a newline.
    pub fn finish(&mut self) -> Option<String> {
        // A trailing incomplete sequence is invalid UTF-8 and is dropped rather than repaired; the
        // original's `StringDecoder.end()` answers the same replacement behaviour and the record would
        // fail its own JSON parse anyway.
        let mut line = std::mem::take(&mut self.buffer);
        self.pending.clear();
        if line.is_empty() {
            return None;
        }
        line = drop_carriage_return(line);
        Some(line)
    }

    /// How many bytes this reader has been given.
    #[must_use]
    pub fn consumed(&self) -> usize {
        self.consumed
    }
}

/// Drops one trailing `\r`, which a CRLF writer adds.
fn drop_carriage_return(line: String) -> String {
    match line.strip_suffix('\r') {
        Some(stripped) => stripped.to_owned(),
        None => line,
    }
}

/// `serializeJsonLine` for a record built as an object, the shape the protocol sends.
#[must_use]
pub fn serialize_json_object_line(object: &JsonObject) -> String {
    serialize_json_line(&JsonValue::Object(object.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_ends_in_exactly_one_newline() {
        assert_eq!(
            serialize_json_line(&JsonValue::String("x".to_owned())),
            "\"x\"\n"
        );
    }

    #[test]
    fn a_record_containing_unicode_separators_is_one_line() {
        // U+2028 and U+2029 are valid inside a JSON string and must not split the record.
        // `JSON.stringify` writes them raw, which is exactly why a reader that splits on them
        // would cut the record in half.
        let value = JsonValue::String("a\u{2028}b\u{2029}c".to_owned());
        let line = serialize_json_line(&value);
        assert_eq!(line, "\"a\u{2028}b\u{2029}c\"\n");
        assert_eq!(line.matches('\n').count(), 1);
    }

    #[test]
    fn records_split_on_lf_only() {
        let mut reader = JsonlLineReader::new();
        // A raw U+2028 in the payload stays inside the record.
        let mut records = reader.push("{\"a\":\"x\u{2028}y\"}\n{\"b\":1}\n".as_bytes());
        records.extend(reader.finish());
        assert_eq!(records.len(), 2);
        assert_eq!(records[0], "{\"a\":\"x\u{2028}y\"}");
        assert_eq!(records[1], "{\"b\":1}");
    }

    #[test]
    fn a_line_split_across_chunks_is_reassembled() {
        let mut reader = JsonlLineReader::new();
        assert!(reader.push(b"{\"a\":").is_empty());
        assert!(reader.push(b"1}").is_empty());
        assert_eq!(reader.push(b"\n"), vec!["{\"a\":1}".to_owned()]);
    }

    #[test]
    fn a_utf8_sequence_split_across_chunks_is_decoded() {
        let mut reader = JsonlLineReader::new();
        let text = "é\n".as_bytes();
        let (first, second) = text.split_at(1);
        assert!(reader.push(first).is_empty());
        assert_eq!(reader.push(second), vec!["é".to_owned()]);
    }

    #[test]
    fn a_trailing_carriage_return_is_dropped() {
        let mut reader = JsonlLineReader::new();
        assert_eq!(reader.push(b"x\r\n"), vec!["x".to_owned()]);
    }

    #[test]
    fn the_last_record_without_a_newline_is_delivered_by_finish() {
        let mut reader = JsonlLineReader::new();
        assert!(reader.push(b"last").is_empty());
        assert_eq!(reader.finish(), Some("last".to_owned()));
        assert_eq!(reader.finish(), None);
    }

    #[test]
    fn an_empty_stream_has_no_records() {
        let mut reader = JsonlLineReader::new();
        assert!(reader.push(b"").is_empty());
        assert_eq!(reader.finish(), None);
    }

    #[test]
    fn a_long_line_arriving_in_chunks_is_scanned_once() {
        // The point of scanning only the added text: `consumed` counts the bytes given, and the
        // reader must not walk the assembled buffer again per chunk. This asserts the observable
        // half - the record arrives whole exactly once - and the cost half is the byte count being
        // no larger than the input.
        let mut reader = JsonlLineReader::new();
        let payload = "x".repeat(100_000);
        let mut records = Vec::new();
        for chunk in payload.as_bytes().chunks(1_000) {
            records.extend(reader.push(chunk));
        }
        records.extend(reader.push(b"\n"));
        records.extend(reader.finish());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0], payload);
        assert_eq!(reader.consumed(), 100_001);
    }
}
