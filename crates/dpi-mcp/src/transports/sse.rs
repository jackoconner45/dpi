// Server-sent events, as MCP's Streamable HTTP transport consumes them, from `consumeSseStream`.
//
// The parser is the WHATWG event-stream algorithm with the original's additions: an event's data is
// bounded in bytes so a stream of `data:` lines that never ends cannot grow without bound, and the
// `id` field is ignored (as the spec requires) when it contains a NUL.
//
// Line endings are the interesting part. SSE allows CRLF, LF, and a lone CR, and a CRLF may be split
// across two network chunks, so the parser remembers that the previous chunk ended with a CR and
// drops a leading LF in the next one. Getting that wrong duplicates line breaks in multi-line data,
// which changes a JSON-RPC message's bytes.

use crate::error::McpError;
use crate::http::BodyStream;
use crate::transports::transport::DEFAULT_MAX_MESSAGE_BYTES;

/// One dispatched event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
}

/// A handler for each event's data.
pub type EventHandler<'a> = Box<dyn FnMut(SseEvent) + Send + 'a>;
/// A handler for each `id` field.
pub type IdHandler<'a> = Box<dyn FnMut(&str) + Send + 'a>;
/// A handler for each valid `retry` field, in milliseconds.
pub type RetryHandler<'a> = Box<dyn FnMut(u64) + Send + 'a>;

/// What to do with each parsed event.
///
/// The callbacks may borrow the caller's buffers: the stream is consumed to completion inside
/// `consume_sse_stream`, so nothing outlives the call that started it.
pub struct ConsumeSseOptions<'a> {
    pub max_event_bytes: Option<usize>,
    pub on_event: EventHandler<'a>,
    /// Called for every `id` field, including events without data (resumption priming events).
    pub on_id: Option<IdHandler<'a>>,
    /// Called for every valid `retry` field, in milliseconds.
    pub on_retry: Option<RetryHandler<'a>>,
}

/// The incremental parser. Split from the stream loop so tests can feed chunks by hand.
struct Parser {
    pending_line: String,
    pending_line_bytes: usize,
    event_name: Option<String>,
    event_id: Option<String>,
    data_lines: Vec<String>,
    /// Bytes of the pending event's data, including the `\n` joins, so events streamed as many short
    /// `data:` lines without a terminating blank line cannot grow without bound.
    data_bytes: usize,
    max_event_bytes: usize,
    skip_leading_lf: bool,
}

impl Parser {
    fn new(max_event_bytes: usize) -> Self {
        Self {
            pending_line: String::new(),
            pending_line_bytes: 0,
            event_name: None,
            event_id: None,
            data_lines: Vec::new(),
            data_bytes: 0,
            max_event_bytes,
            skip_leading_lf: false,
        }
    }

    fn dispatch(&mut self, options: &mut ConsumeSseOptions<'_>) {
        if self.data_lines.is_empty() {
            self.event_name = None;
            self.event_id = None;
            return;
        }
        let data = self.data_lines.join("\n");
        (options.on_event)(SseEvent {
            event: self.event_name.take(),
            data,
            id: self.event_id.take(),
        });
        self.event_name = None;
        self.event_id = None;
        self.data_lines.clear();
        self.data_bytes = 0;
    }

    fn process_line(
        &mut self,
        line: &str,
        options: &mut ConsumeSseOptions<'_>,
    ) -> Result<(), McpError> {
        if line.is_empty() {
            self.dispatch(options);
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "data" => {
                self.data_bytes += value.len() + usize::from(!self.data_lines.is_empty());
                if self.data_bytes > self.max_event_bytes {
                    return Err(McpError::transport(format!(
                        "MCP SSE event exceeds {} bytes",
                        self.max_event_bytes
                    )));
                }
                self.data_lines.push(value.to_string());
            }
            "event" => self.event_name = Some(value.to_string()),
            "id" => {
                if !value.contains('\0') {
                    self.event_id = Some(value.to_string());
                    if let Some(on_id) = &mut options.on_id {
                        on_id(value);
                    }
                }
            }
            "retry" => {
                // `/^\d+$/`: digits only, so a sign or fraction is not a retry hint.
                if let (true, Some(on_retry)) = (
                    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()),
                    &mut options.on_retry,
                ) {
                    if let Ok(delay) = value.parse::<u64>() {
                        on_retry(delay);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Scan text for line breaks, running complete lines through the parser.
    fn consume_lines(
        &mut self,
        text: &str,
        options: &mut ConsumeSseOptions<'_>,
    ) -> Result<(), McpError> {
        let bytes = text.as_bytes();
        let mut start = 0;
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            if byte != b'\r' && byte != b'\n' {
                index += 1;
                continue;
            }
            // Both slices are on ASCII boundaries, so they are valid UTF-8.
            let mut line = std::mem::take(&mut self.pending_line);
            line.push_str(&text[start..index]);
            self.pending_line_bytes = 0;
            self.process_line(&line, options)?;
            if byte == b'\r' {
                if index + 1 < bytes.len() {
                    if bytes[index + 1] == b'\n' {
                        index += 1;
                    }
                } else {
                    // A CRLF split across chunks: the next chunk's leading LF belongs to this CR.
                    self.skip_leading_lf = true;
                }
            }
            index += 1;
            start = index;
        }
        let rest = &text[start..];
        self.pending_line.push_str(rest);
        self.pending_line_bytes += rest.len();
        Ok(())
    }

    fn feed(&mut self, text: &str, options: &mut ConsumeSseOptions<'_>) -> Result<(), McpError> {
        // A CRLF split across chunks: the CR already ended the line, so the LF is dropped.
        let text = if self.skip_leading_lf {
            if text.is_empty() {
                return Ok(());
            }
            self.skip_leading_lf = false;
            text.strip_prefix('\n').unwrap_or(text)
        } else {
            text
        };
        self.consume_lines(text, options)?;
        if self.pending_line_bytes > self.max_event_bytes {
            return Err(McpError::transport(format!(
                "MCP SSE event exceeds {} bytes",
                self.max_event_bytes
            )));
        }
        Ok(())
    }

    fn finish(&mut self, options: &mut ConsumeSseOptions<'_>) -> Result<(), McpError> {
        let pending = std::mem::take(&mut self.pending_line);
        if !pending.is_empty() {
            self.process_line(&pending, options)?;
        }
        self.dispatch(options);
        Ok(())
    }
}

/// Consume an SSE body until it ends, dispatching each event.
///
/// Bytes are decoded as UTF-8 with replacement, as `TextDecoder` does without `fatal`, so a chunk
/// boundary inside a multi-byte character cannot fail the stream.
pub async fn consume_sse_stream<'a>(
    mut body: BodyStream,
    mut options: ConsumeSseOptions<'a>,
) -> Result<(), McpError> {
    let max_event_bytes = options.max_event_bytes.unwrap_or(DEFAULT_MAX_MESSAGE_BYTES);
    let mut parser = Parser::new(max_event_bytes);
    // The undecoded tail of a multi-byte character, kept across chunks.
    let mut carry: Vec<u8> = Vec::new();
    while let Some(chunk) = body.recv().await {
        let chunk = chunk?;
        let (text, rest) = decode_chunk(&carry, &chunk);
        carry = rest;
        parser.feed(&text, &mut options)?;
    }
    if !carry.is_empty() {
        parser.feed(&String::from_utf8_lossy(&carry), &mut options)?;
    }
    parser.finish(&mut options)?;
    Ok(())
}

/// Decode `bytes` after an incomplete `carry` sequence. Returns the text and the bytes of a trailing
/// incomplete sequence, which the caller must prepend to the next chunk.
fn decode_chunk(carry: &[u8], bytes: &[u8]) -> (String, Vec<u8>) {
    let mut buffer = Vec::with_capacity(carry.len() + bytes.len());
    buffer.extend_from_slice(carry);
    buffer.extend_from_slice(bytes);
    // How many trailing bytes form an incomplete UTF-8 sequence.
    let mut split = buffer.len();
    for back in 1..=3.min(buffer.len()) {
        let byte = buffer[buffer.len() - back];
        if byte & 0b1100_0000 == 0b1000_0000 {
            // A continuation byte: keep looking for the lead.
            continue;
        }
        let needed = if byte & 0b1000_0000 == 0 {
            1
        } else if byte & 0b1110_0000 == 0b1100_0000 {
            2
        } else if byte & 0b1111_0000 == 0b1110_0000 {
            3
        } else if byte & 0b1111_1000 == 0b1111_0000 {
            4
        } else {
            // A stray continuation or invalid lead: let the lossy decode handle it.
            1
        };
        if needed > back {
            split = buffer.len() - back;
        }
        break;
    }
    let rest = buffer.split_off(split);
    (String::from_utf8_lossy(&buffer).into_owned(), rest)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Feed `chunks` through the parser and collect what each callback saw.
    fn collect(chunks: &[&str]) -> (Vec<SseEvent>, Vec<String>, Vec<u64>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let ids = Arc::new(Mutex::new(Vec::new()));
        let retries = Arc::new(Mutex::new(Vec::new()));
        let (events_sink, ids_sink, retries_sink) =
            (Arc::clone(&events), Arc::clone(&ids), Arc::clone(&retries));
        // The channel is larger than the input so every chunk is queued before the parser runs.
        let (sender, receiver) = tokio::sync::mpsc::channel(chunks.len().max(1) + 1);
        for chunk in chunks {
            sender
                .try_send(Ok(chunk.as_bytes().to_vec()))
                .expect("queued");
        }
        drop(sender);
        let options = ConsumeSseOptions {
            max_event_bytes: None,
            on_event: Box::new(move |event| events_sink.lock().expect("events").push(event)),
            on_id: Some(Box::new(move |id| {
                ids_sink.lock().expect("ids").push(id.to_string())
            })),
            on_retry: Some(Box::new(move |delay| {
                retries_sink.lock().expect("retries").push(delay)
            })),
        };
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(consume_sse_stream(receiver, options))
            .expect("stream");
        let events = std::mem::take(&mut *events.lock().expect("events"));
        let ids = std::mem::take(&mut *ids.lock().expect("ids"));
        let retries = std::mem::take(&mut *retries.lock().expect("retries"));
        (events, ids, retries)
    }

    fn single_event(data: &str) -> SseEvent {
        SseEvent {
            event: None,
            data: data.to_string(),
            id: None,
        }
    }

    #[test]
    fn crlf_lf_and_cr_all_separate_events() {
        let expected = vec![
            SseEvent {
                event: None,
                data: "a\nb".into(),
                id: Some("1".into()),
            },
            single_event("c"),
        ];
        for separator in ["\n", "\r\n", "\r"] {
            let text = ["id: 1", "data: a", "data: b", "", "data: c", "", ""].join(separator);
            let (events, _, _) = collect(&[&text]);
            assert_eq!(events, expected, "separator {separator:?}");
        }
    }

    #[test]
    fn a_crlf_split_across_chunks_does_not_duplicate_a_line_break() {
        let (events, _, _) = collect(&["id: 1\rdata: a\r\ndata: b\n\r", "\ndata: c\r\r"]);
        assert_eq!(
            events,
            vec![
                SseEvent {
                    event: None,
                    data: "a\nb".into(),
                    id: Some("1".into()),
                },
                single_event("c"),
            ]
        );
    }

    #[test]
    fn one_character_per_chunk_matches_a_single_chunk() {
        let text = "id: 1\ndata: a\ndata: b\n\ndata: c\n\n";
        let (expected, _, _) = collect(&[text]);
        let chunks: Vec<String> = text.chars().map(String::from).collect();
        let borrowed: Vec<&str> = chunks.iter().map(String::as_str).collect();
        let (actual, _, _) = collect(&borrowed);
        assert_eq!(actual, expected);
    }

    #[test]
    fn comments_ids_and_retry_fields_are_handled() {
        let (events, ids, retries) = collect(&[
            ": keepalive\r\nid: 7\r\nretry: 250\r\ndata: {\"one\":\r\n",
            "data: 1}\r\n\r\n",
        ]);
        assert_eq!(
            events,
            vec![SseEvent {
                event: None,
                data: "{\"one\":\n1}".into(),
                id: Some("7".into()),
            }]
        );
        assert_eq!(ids, vec!["7".to_string()]);
        assert_eq!(retries, vec![250]);
    }

    #[test]
    fn named_events_keep_their_name_and_an_id_with_a_nul_is_ignored() {
        let (events, ids, _) = collect(&["event: custom\nid: a\0b\ndata: x\n\n"]);
        assert_eq!(
            events,
            vec![SseEvent {
                event: Some("custom".into()),
                data: "x".into(),
                id: None,
            }]
        );
        assert!(ids.is_empty());
    }

    #[test]
    fn multi_byte_characters_split_across_chunks_survive() {
        let text = "data: h\u{e9}llo \u{1f30d}\n\n";
        let bytes = text.as_bytes();
        let mut chunks: Vec<String> = Vec::new();
        for chunk in bytes.chunks(1) {
            chunks.push(String::from_utf8_lossy(chunk).into_owned());
        }
        // One byte per chunk cannot be expressed as valid UTF-8 strings, so the parser is driven
        // through its byte decoder instead.
        let (sender, receiver) = tokio::sync::mpsc::channel(byte_len(text) + 1);
        for chunk in bytes.chunks(1) {
            sender.try_send(Ok(chunk.to_vec())).expect("queued");
        }
        drop(sender);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let options = ConsumeSseOptions {
            max_event_bytes: None,
            on_event: Box::new(move |event| sink.lock().expect("events").push(event)),
            on_id: None,
            on_retry: None,
        };
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(consume_sse_stream(receiver, options))
            .expect("stream");
        let events = std::mem::take(&mut *events.lock().expect("events"));
        assert_eq!(events, vec![single_event("h\u{e9}llo \u{1f30d}")]);
        assert!(!chunks.is_empty());
    }

    fn byte_len(text: &str) -> usize {
        text.len()
    }

    #[test]
    fn an_event_over_the_limit_fails_the_stream() {
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        sender
            .try_send(Ok(format!("data: {}\n\n", "x".repeat(64)).into_bytes()))
            .expect("queued");
        drop(sender);
        let options = ConsumeSseOptions {
            max_event_bytes: Some(32),
            on_event: Box::new(|_event| {}),
            on_id: None,
            on_retry: None,
        };
        let error = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(consume_sse_stream(receiver, options))
            .expect_err("too large");
        assert_eq!(error.to_string(), "MCP SSE event exceeds 32 bytes");
    }
}
