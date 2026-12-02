// Bash command execution with streaming sanitization and cancellation, ported from
// `core/bash-executor.ts`.

use dpi_ai_core::CancelToken;

use crate::ansi::{split_incomplete_ansi_suffix, strip_ansi};
use crate::core::tools::bash::{BashOperations, ExecError, ExecOptions};
use crate::output_files::{OutputFileResult, OutputFileStream, create_output_file_stream};
use crate::shell::sanitize_binary_output;
use crate::truncate::{DEFAULT_MAX_BYTES, TruncationOptions, truncate_tail};

/// Options controlling streaming and cancellation in [`execute_bash_with_operations`].
pub struct BashExecutorOptions<'a> {
    /// Callback invoked with sanitized output chunks as they arrive.
    pub on_chunk: Option<&'a mut (dyn FnMut(&str) + Send)>,
    /// Optional cancellation token.
    pub signal: Option<CancelToken>,
}

/// Completed result from executing a bash command via [`BashOperations`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BashResult {
    /// Combined stdout + stderr output (sanitized, possibly tail-truncated).
    pub output: String,
    /// Exit code, or `None` when cancelled.
    pub exit_code: Option<i32>,
    /// Whether the command was cancelled via signal.
    pub cancelled: bool,
    /// Whether output was truncated from the full captured stream.
    pub truncated: bool,
    /// Path to temp log containing full output when truncation occurred and saving succeeded.
    pub full_output_path: Option<String>,
    /// Error message when full output exceeded limits and saving failed.
    pub full_output_error: Option<String>,
}

/// Execute `command` in `cwd` using custom [`BashOperations`], streaming sanitized output and
/// persisting oversized logs to a temporary file.
pub async fn execute_bash_with_operations(
    command: &str,
    cwd: &str,
    operations: &dyn BashOperations,
    mut options: BashExecutorOptions<'_>,
) -> Result<BashResult, ExecError> {
    let max_output_bytes = DEFAULT_MAX_BYTES * 2;
    let signal = options.signal.clone().unwrap_or_default();

    struct Collector<'a> {
        output_chunks: Vec<String>,
        output_bytes: usize,
        discarded_output: bool,
        max_output_bytes: usize,
        temp_file: Option<OutputFileStream>,
        total_bytes: usize,
        pending_ansi: String,
        pending_utf8: Vec<u8>,
        on_chunk: Option<&'a mut (dyn FnMut(&str) + Send)>,
    }

    impl<'a> Collector<'a> {
        fn ensure_temp_file(&mut self) {
            if self.temp_file.is_some() {
                return;
            }
            let mut stream = create_output_file_stream("dpi-bash", ".log");
            for chunk in &self.output_chunks {
                stream.write(chunk.as_bytes());
            }
            self.temp_file = Some(stream);
        }

        fn append_text(&mut self, raw_text: &str) {
            let text = sanitize_binary_output(&strip_ansi(raw_text)).replace('\r', "");
            if text.is_empty() {
                return;
            }
            if self.total_bytes > DEFAULT_MAX_BYTES {
                self.ensure_temp_file();
            }
            if let Some(stream) = &mut self.temp_file {
                stream.write(text.as_bytes());
            }
            self.output_bytes += text.len();
            self.output_chunks.push(text.clone());
            while self.output_bytes > self.max_output_bytes && self.output_chunks.len() > 1 {
                let removed = self.output_chunks.remove(0);
                self.output_bytes -= removed.len();
                self.discarded_output = true;
            }
            if let Some(cb) = &mut self.on_chunk {
                cb(&text);
            }
        }

        fn decode_chunk(&mut self, data: &[u8]) {
            self.total_bytes += data.len();
            self.pending_utf8.extend_from_slice(data);
            let valid_up_to = match std::str::from_utf8(&self.pending_utf8) {
                Ok(_) => self.pending_utf8.len(),
                Err(err) if err.error_len().is_none() => err.valid_up_to(),
                Err(_) => {
                    let lossy = String::from_utf8_lossy(&self.pending_utf8).into_owned();
                    self.pending_utf8.clear();
                    self.feed_decoded(&lossy);
                    return;
                }
            };
            if valid_up_to == 0 {
                return;
            }
            let decoded = std::str::from_utf8(&self.pending_utf8[..valid_up_to])
                .expect("valid UTF-8 prefix")
                .to_owned();
            self.pending_utf8.drain(..valid_up_to);
            self.feed_decoded(&decoded);
        }

        fn feed_decoded(&mut self, chunk: &str) {
            let mut combined = String::with_capacity(self.pending_ansi.len() + chunk.len());
            combined.push_str(&self.pending_ansi);
            combined.push_str(chunk);
            let split = split_incomplete_ansi_suffix(&combined);
            self.pending_ansi = split.pending.to_owned();
            self.append_text(&split.complete);
        }

        fn flush(&mut self) {
            let mut rest = std::mem::take(&mut self.pending_ansi);
            if !self.pending_utf8.is_empty() {
                rest.push_str(&String::from_utf8_lossy(&self.pending_utf8));
                self.pending_utf8.clear();
            }
            if !rest.is_empty() {
                self.append_text(&rest);
            }
        }
    }

    let mut collector = Collector {
        output_chunks: Vec::new(),
        output_bytes: 0,
        discarded_output: false,
        max_output_bytes,
        temp_file: None,
        total_bytes: 0,
        pending_ansi: String::new(),
        pending_utf8: Vec::new(),
        on_chunk: options.on_chunk.take(),
    };

    let exec_result = {
        let mut on_data = |bytes: &[u8]| collector.decode_chunk(bytes);
        operations
            .exec(
                command,
                cwd,
                ExecOptions {
                    on_data: &mut on_data,
                    signal: signal.clone(),
                    timeout: None,
                    env: None,
                },
            )
            .await
    };

    let exit_code = match exec_result {
        Ok(code) => Some(code),
        Err(err) => {
            if !signal.is_cancelled() {
                if let Some(stream) = &mut collector.temp_file {
                    let _ = stream.close();
                }
                return Err(err);
            }
            None
        }
    };

    let cancelled = signal.is_cancelled();
    collector.flush();
    let full_output = collector.output_chunks.concat();
    let truncation = truncate_tail(&full_output, TruncationOptions::default());
    if truncation.truncated {
        collector.ensure_temp_file();
    }
    let saved = collector.temp_file.as_mut().map(OutputFileStream::close);
    let truncated = collector.discarded_output || truncation.truncated;

    let full_output_path = match &saved {
        Some(OutputFileResult::Saved { path }) => Some(path.to_string_lossy().into_owned()),
        _ => None,
    };
    let full_output_error = match &saved {
        Some(OutputFileResult::Failed { error }) if truncated => Some(error.clone()),
        _ => None,
    };

    Ok(BashResult {
        output: if truncation.truncated {
            truncation.content
        } else {
            full_output
        },
        exit_code: if cancelled { None } else { exit_code },
        cancelled,
        truncated,
        full_output_path,
        full_output_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeOps {
        chunks: Vec<Vec<u8>>,
        exit_code: i32,
    }

    #[async_trait::async_trait]
    impl BashOperations for FakeOps {
        async fn exec(
            &self,
            _command: &str,
            _cwd: &str,
            options: ExecOptions<'_>,
        ) -> Result<i32, ExecError> {
            for chunk in &self.chunks {
                (options.on_data)(chunk);
            }
            Ok(self.exit_code)
        }
    }

    #[tokio::test]
    async fn streams_stripped_chunks_and_collects_output() {
        let ops = FakeOps {
            chunks: vec![b"\x1b[31mhi\x1b".to_vec(), b"[0m there\r\n".to_vec()],
            exit_code: 0,
        };
        let mut streamed = String::new();
        let res = execute_bash_with_operations(
            "echo hi",
            "/tmp",
            &ops,
            BashExecutorOptions {
                on_chunk: Some(&mut |chunk| streamed.push_str(chunk)),
                signal: None,
            },
        )
        .await
        .expect("bash succeeds");

        assert_eq!(streamed, "hi there\n");
        assert_eq!(res.output, "hi there\n");
        assert_eq!(res.exit_code, Some(0));
        assert!(!res.cancelled);
        assert!(!res.truncated);
    }
}
