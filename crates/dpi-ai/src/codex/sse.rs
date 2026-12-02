// The SSE body of a Codex request: `parseSSE` in `api/openai-codex-responses.ts`.
//
// The shared `SseDecoder` does the framing; what is Codex's own is the `data` handling: a trimmed
// payload, `[DONE]` skipped rather than parsed, and a payload that is not JSON reported as a
// protocol failure instead of being dropped.
//
// A malformed payload's *message* is V8's `JSON.parse` text in the original, which no other JSON
// implementation reproduces. The prefix is the contract; the reason after it is the port's, and the
// recorded case names that difference.

use dpi_ai_core::json::JsonValue;

use crate::codex::errors::CodexError;
use crate::js;
use crate::sse::SseDecoder;

/// `parseSSE`'s incremental form: one decoder, fed a chunk at a time.
pub(crate) struct CodexSseStream {
    decoder: SseDecoder,
}

impl CodexSseStream {
    /// A decoder with nothing buffered.
    pub(crate) fn new() -> Self {
        Self {
            decoder: SseDecoder::new(),
        }
    }

    /// The events `chunk` completes.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<Vec<JsonValue>, CodexError> {
        let events = self.decoder.push(chunk);
        Self::events(events)
    }

    /// The events left when the body ends, including one the body ended without a blank line.
    pub(crate) fn end(&mut self) -> Result<Vec<JsonValue>, CodexError> {
        let events = self.decoder.end();
        Self::events(events)
    }

    fn events(events: Vec<crate::sse::ServerSentEvent>) -> Result<Vec<JsonValue>, CodexError> {
        let mut parsed = Vec::new();
        for event in events {
            let data = js::trim(&event.data);
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let value = JsonValue::parse(data).map_err(|error| {
                CodexError::Protocol(format!("Invalid Codex SSE JSON: {error}"))
            })?;
            parsed.push(value);
        }
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_done_marker_and_a_blank_payload_are_skipped() {
        let mut stream = CodexSseStream::new();
        let events = stream
            .push(b"data: \n\ndata: [DONE]\n\ndata: {\"type\":\"response.created\"}\n\n")
            .expect("events");
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].get("type").and_then(JsonValue::as_str),
            Some("response.created")
        );
    }

    #[test]
    fn an_event_split_across_chunks_is_parsed_once() {
        let mut stream = CodexSseStream::new();
        assert!(
            stream
                .push(b"data: {\"type\":\"resp")
                .expect("events")
                .is_empty()
        );
        let events = stream.push(b"onse.created\"}\n\n").expect("events");
        assert_eq!(events.len(), 1);
        assert!(stream.end().expect("end").is_empty());
    }

    #[test]
    fn a_malformed_payload_names_the_decoder() {
        let mut stream = CodexSseStream::new();
        let error = stream.push(b"data: {not json\n\n").expect_err("a failure");
        assert!(
            error.message().starts_with("Invalid Codex SSE JSON: "),
            "{}",
            error.message()
        );
        assert!(
            error.is_non_transport(),
            "a protocol failure does not retry"
        );
    }
}
