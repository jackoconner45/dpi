// MCP's stdio framing: newline-delimited JSON-RPC on stdout, a bounded stderr tail for diagnostics.
//
// Ported from `transports/lines.ts`. Two properties of the original are load bearing:
//
//   * A message that arrives in many chunks is joined once, when its newline arrives, so a 16 MiB
//     reply costs one copy rather than one per chunk. The port accumulates chunks and concatenates
//     on completion for the same reason.
//   * An oversized message is reported and dropped, and reading continues at the next newline, so
//     one bad message does not desynchronize the stream.
//
// The reader is synchronous on purpose: it is called from a stdout reader task and from tests that
// feed bytes by hand, and it owns no reactor.

use std::sync::Arc;

use crate::error::McpError;
use crate::protocol::jsonrpc::{JsonRpcMessage, parse_json_rpc_text};
use crate::transports::transport::DEFAULT_MAX_MESSAGE_BYTES;

const DEFAULT_MAX_STDERR_BYTES: usize = 64 * 1024;

/// A transport's stderr handler: every chunk, decoded as UTF-8.
pub type StderrHandler = Arc<dyn Fn(&str) + Send + Sync>;

/// What a reader reports to. Boxed closures so a transport can forward to its own listeners.
pub struct JsonRpcLineReaderOptions {
    pub max_message_bytes: Option<usize>,
    pub max_stderr_bytes: Option<usize>,
    /// Every stderr chunk, decoded as UTF-8.
    pub on_stderr: Option<StderrHandler>,
    pub on_message: Box<dyn Fn(JsonRpcMessage) + Send + Sync>,
    pub on_error: Box<dyn Fn(McpError) + Send + Sync>,
}

/// Reads a program's output as MCP's stdio framing.
pub struct JsonRpcLineReader {
    options: JsonRpcLineReaderOptions,
    /// The bytes of the incomplete message received so far.
    stdout_chunks: Vec<Vec<u8>>,
    stdout_pending_bytes: usize,
    stderr_buffer: Vec<u8>,
}

impl JsonRpcLineReader {
    pub fn new(options: JsonRpcLineReaderOptions) -> Self {
        Self {
            options,
            stdout_chunks: Vec::new(),
            stdout_pending_bytes: 0,
            stderr_buffer: Vec::new(),
        }
    }

    fn max_message_bytes(&self) -> usize {
        self.options
            .max_message_bytes
            .unwrap_or(DEFAULT_MAX_MESSAGE_BYTES)
    }

    /// The last `max_stderr_bytes` (default 64 KiB) of stderr.
    pub fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr_buffer).into_owned()
    }

    /// Take the next stdout bytes and report every complete message, or the error parsing it.
    pub fn read_stdout(&mut self, chunk: &[u8]) {
        let max_message_bytes = self.max_message_bytes();
        let mut start = 0;
        loop {
            let Some(offset) = chunk[start..].iter().position(|byte| *byte == 0x0a) else {
                if start < chunk.len() {
                    self.stdout_chunks.push(chunk[start..].to_vec());
                    self.stdout_pending_bytes += chunk.len() - start;
                }
                if self.stdout_pending_bytes > max_message_bytes {
                    self.stdout_chunks.clear();
                    self.stdout_pending_bytes = 0;
                    (self.options.on_error)(McpError::transport(format!(
                        "MCP stdio message exceeds {max_message_bytes} bytes"
                    )));
                }
                return;
            };
            let newline = start + offset;
            if self.stdout_chunks.is_empty() {
                // The common case: this message began in this chunk, so it is scanned once.
                self.dispatch(&chunk[start..newline], max_message_bytes);
            } else {
                // The message began in an earlier chunk: join its pieces exactly once, here.
                self.stdout_chunks.push(chunk[start..newline].to_vec());
                let joined: Vec<u8> = self
                    .stdout_chunks
                    .iter()
                    .flat_map(|part| part.iter().copied())
                    .collect();
                self.stdout_chunks.clear();
                self.stdout_pending_bytes = 0;
                self.dispatch(&joined, max_message_bytes);
            }
            start = newline + 1;
        }
    }

    /// Report one complete line, with the trailing CR removed as the original does.
    fn dispatch(&self, line: &[u8], max_message_bytes: usize) {
        if line.len() > max_message_bytes {
            (self.options.on_error)(McpError::transport(format!(
                "MCP stdio message exceeds {max_message_bytes} bytes"
            )));
            return;
        }
        let text = String::from_utf8_lossy(line);
        let text = text.strip_suffix('\r').unwrap_or(&text);
        // `/^\s*$/`: blank lines and whitespace-only lines separate messages.
        if text.trim().is_empty() {
            return;
        }
        match parse_json_rpc_text(text) {
            Ok(message) => (self.options.on_message)(message),
            Err(error) => (self.options.on_error)(error),
        }
    }

    /// Take the next stderr bytes into the tail and pass them to `on_stderr`.
    pub fn read_stderr(&mut self, chunk: &[u8]) {
        let max_stderr_bytes = self
            .options
            .max_stderr_bytes
            .unwrap_or(DEFAULT_MAX_STDERR_BYTES);
        self.stderr_buffer.extend_from_slice(chunk);
        if self.stderr_buffer.len() > max_stderr_bytes {
            let excess = self.stderr_buffer.len() - max_stderr_bytes;
            self.stderr_buffer.drain(..excess);
        }
        if let Some(on_stderr) = &self.options.on_stderr {
            on_stderr(&String::from_utf8_lossy(chunk));
        }
    }

    /// End stdout: a message without its newline is reported as an error and dropped.
    pub fn end(&mut self) {
        let pending: Vec<u8> = self
            .stdout_chunks
            .iter()
            .flat_map(|part| part.iter().copied())
            .collect();
        if !String::from_utf8_lossy(&pending).trim().is_empty() {
            (self.options.on_error)(McpError::transport(
                "MCP stdio server closed with an incomplete JSON-RPC message",
            ));
        }
        self.stdout_chunks.clear();
        self.stdout_pending_bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    struct Recorder {
        messages: Arc<Mutex<Vec<JsonRpcMessage>>>,
        errors: Arc<Mutex<Vec<String>>>,
        stderr: Arc<Mutex<Vec<String>>>,
    }

    fn reader(max_message_bytes: Option<usize>) -> (JsonRpcLineReader, Recorder) {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let errors = Arc::new(Mutex::new(Vec::new()));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let recorder = Recorder {
            messages: Arc::clone(&messages),
            errors: Arc::clone(&errors),
            stderr: Arc::clone(&stderr),
        };
        let stderr_for_reader = Arc::clone(&stderr);
        let reader = JsonRpcLineReader::new(JsonRpcLineReaderOptions {
            max_message_bytes,
            max_stderr_bytes: None,
            on_stderr: Some(Arc::new(move |chunk: &str| {
                stderr_for_reader
                    .lock()
                    .expect("stderr")
                    .push(chunk.to_string());
            })),
            on_message: Box::new(move |message| message_recorder(&messages, message)),
            on_error: Box::new(move |error| {
                errors.lock().expect("errors").push(error.to_string());
            }),
        });
        (reader, recorder)
    }

    fn message_recorder(sink: &Arc<Mutex<Vec<JsonRpcMessage>>>, message: JsonRpcMessage) {
        sink.lock().expect("messages").push(message);
    }

    fn feed(reader: &mut JsonRpcLineReader, bytes: &[u8], chunk_size: usize) {
        for chunk in bytes.chunks(chunk_size) {
            reader.read_stdout(chunk);
        }
    }

    #[test]
    fn every_split_position_yields_the_same_messages() {
        let input = [
            r#"{"jsonrpc":"2.0","id":1,"result":{"text":"héllo 🌍"}}"#.to_string(),
            String::new(),
            r#"{"jsonrpc":"2.0","method":"notifications/x"}"#.to_string() + "\r",
            "not json".to_string(),
            r#"{"jsonrpc":"2.0","id":2,"result":{}}"#.to_string(),
            String::new(),
        ]
        .join("\n");
        for chunk_size in 1..=input.len() {
            let (mut reader, recorder) = reader(None);
            feed(&mut reader, input.as_bytes(), chunk_size);
            reader.end();
            let messages = recorder.messages.lock().expect("messages");
            assert_eq!(messages.len(), 3, "chunk size {chunk_size}");
            assert_eq!(
                messages[0].to_line(),
                r#"{"jsonrpc":"2.0","id":1,"result":{"text":"héllo 🌍"}}"#
            );
            assert_eq!(
                messages[2].to_line(),
                r#"{"jsonrpc":"2.0","id":2,"result":{}}"#
            );
            assert_eq!(recorder.errors.lock().expect("errors").len(), 1);
        }
    }

    #[test]
    fn an_oversized_message_is_dropped_and_reading_continues() {
        let (mut reader, recorder) = reader(Some(64));
        feed(&mut reader, "\"a\"".repeat(50).as_bytes(), 10);
        let next = r#"{"jsonrpc":"2.0","id":2,"result":{}}"#;
        feed(
            &mut reader,
            format!("{}\n{next}\n", "\"a\"".repeat(50)).as_bytes(),
            10,
        );
        assert_eq!(
            recorder
                .errors
                .lock()
                .expect("errors")
                .first()
                .map(String::as_str),
            Some("MCP stdio message exceeds 64 bytes")
        );
        let messages = recorder.messages.lock().expect("messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].to_line(), next);
    }

    #[test]
    fn an_incomplete_final_message_is_reported() {
        let (mut reader, recorder) = reader(None);
        feed(&mut reader, br#"{"jsonrpc":"2.0","#, 4);
        reader.end();
        assert_eq!(
            *recorder.errors.lock().expect("errors"),
            vec!["MCP stdio server closed with an incomplete JSON-RPC message".to_string()]
        );
    }

    #[test]
    fn stderr_keeps_only_the_tail_and_is_reported_as_it_arrives() {
        let (mut reader, recorder) = reader(None);
        reader.read_stderr("ready\n".as_bytes());
        reader.read_stderr("noise\n".as_bytes());
        assert_eq!(reader.stderr(), "ready\nnoise\n");
        assert_eq!(
            *recorder.stderr.lock().expect("stderr"),
            vec!["ready\n".to_string(), "noise\n".to_string()]
        );
    }

    #[test]
    fn a_crlf_line_ending_is_stripped() {
        let (mut reader, recorder) = reader(None);
        feed(
            &mut reader,
            b"{\"jsonrpc\":\"2.0\",\"method\":\"x\"}\r\n",
            64,
        );
        let messages = recorder.messages.lock().expect("messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].to_line(), r#"{"jsonrpc":"2.0","method":"x"}"#);
    }

    #[test]
    fn a_large_message_split_across_chunks_is_joined() {
        let (mut reader, recorder) = reader(None);
        let text = "x".repeat(1024 * 1024);
        let line = format!(
            "{}\n",
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"text": text}})
        );
        feed(&mut reader, line.as_bytes(), 4096);
        let messages = recorder.messages.lock().expect("messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].to_value(),
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"text": text}})
        );
    }
}
