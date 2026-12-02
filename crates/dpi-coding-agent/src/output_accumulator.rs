// Bounded accumulation of streamed output.
//
// `core/tools/output-accumulator.ts`. Output arrives as byte chunks, is decoded as UTF-8, and is
// needed three ways: a tail for the display snapshot, line and byte totals for pagination, and the
// complete text for a caller that can take more. Keeping every chunk in memory would defeat the
// point, so only a rolling tail is retained and the full output goes to a temp file once it outgrows
// the limits.
//
// ## The pieces that are not obvious
//
//   * **The decoder is incremental.** A chunk can end mid-character, so the incomplete trailing
//     sequence is held back and prepended to the next chunk rather than replaced.
//   * **The retained tail is a byte window, not a line window.** Trimming can start mid-line; the
//     snapshot then drops the partial first line, unless that would leave nothing, which happens
//     when the output is the end of one over-long line.
//   * **Statistics are computed from the chunks, not from the retained text.** `totalLines` and
//     `totalDecodedBytes` describe the whole output even after the tail was trimmed.
//
// The original's file operations return promises because Node's filesystem is asynchronous. Here
// they are synchronous `std::fs` calls: `tokio`'s `fs` feature is not enabled for this crate, and an
// output file is small enough that the copy is not what a run waits for.

use std::io::{Read as _, Seek as _, SeekFrom};

use crate::output_files::{OutputFileResult, OutputFileStream, create_output_file_stream};
use crate::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncatedBy, TruncationOptions, TruncationResult,
    is_blank_line, truncate_tail,
};

/// The limits and prefix an accumulator is created with; an absent value takes the default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputAccumulatorOptions {
    /// Maximum lines kept for display.
    pub max_lines: Option<usize>,
    /// Maximum bytes kept for display.
    pub max_bytes: Option<usize>,
    /// Prefix of the temp file's name, defaulting to `dpi-output`.
    pub temp_file_prefix: Option<String>,
}

/// What a snapshot asks for beyond rendering the tail.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotOptions {
    /// Whether to start keeping the full output when the snapshot is truncated: what a caller that
    /// intends to offer the full output wants, while a caller that only renders the tail avoids the
    /// temp file.
    pub persist_if_truncated: bool,
}

/// What a display snapshot shows, and whether the full output is being kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputSnapshot {
    /// The retained tail, ready to display.
    pub content: String,
    /// The truncation that produced `content`, with the whole output's totals.
    pub truncation: TruncationResult,
    /// Set once the full output goes to a file. While output streams in, `saved` means the file is
    /// being written.
    pub full_output_file: Option<OutputFileResult>,
}

/// The complete output, as much of it as the caller asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FullOutput {
    /// The text.
    pub content: String,
    /// Whether `content` omits part of the output.
    pub truncated: bool,
}

/// Appending to an accumulator that was already finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccumulatorFinished;

impl std::fmt::Display for AccumulatorFinished {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Cannot append to a finished output accumulator")
    }
}

impl std::error::Error for AccumulatorFinished {}

/// Incrementally tracks streaming output with bounded memory.
#[derive(Debug)]
pub struct OutputAccumulator {
    max_lines: usize,
    max_bytes: usize,
    max_rolling_bytes: usize,
    temp_file_prefix: String,
    decoder: Utf8StreamDecoder,
    /// Chunks kept whole until a temp file exists; only a prefix of the output, hence the file.
    raw_chunks: Vec<Vec<u8>>,
    tail_text: String,
    tail_bytes: usize,
    tail_starts_at_line_boundary: bool,
    total_raw_bytes: usize,
    total_decoded_bytes: usize,
    completed_lines: usize,
    total_lines: usize,
    current_line_bytes: usize,
    has_open_line: bool,
    finished: bool,
    temp_file: Option<OutputFileStream>,
}

impl OutputAccumulator {
    /// An accumulator with the given limits.
    #[must_use]
    pub fn new(options: OutputAccumulatorOptions) -> Self {
        let max_lines = options.max_lines.unwrap_or(DEFAULT_MAX_LINES);
        let max_bytes = options.max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
        Self {
            max_lines,
            max_bytes,
            max_rolling_bytes: (max_bytes * 2).max(1),
            temp_file_prefix: options
                .temp_file_prefix
                .unwrap_or_else(|| "dpi-output".to_owned()),
            decoder: Utf8StreamDecoder::new(),
            raw_chunks: Vec::new(),
            tail_text: String::new(),
            tail_bytes: 0,
            tail_starts_at_line_boundary: true,
            total_raw_bytes: 0,
            total_decoded_bytes: 0,
            completed_lines: 0,
            total_lines: 0,
            current_line_bytes: 0,
            has_open_line: false,
            finished: false,
            temp_file: None,
        }
    }

    /// Appends a chunk of output.
    ///
    /// A finished accumulator refuses the chunk instead of silently dropping it: a caller that
    /// appends after `finish` has lost track of the stream, and the original throws there too.
    pub fn append(&mut self, data: &[u8]) -> Result<(), AccumulatorFinished> {
        if self.finished {
            return Err(AccumulatorFinished);
        }
        self.total_raw_bytes += data.len();
        let decoded = self.decoder.push(data);
        self.append_decoded_text(&decoded);

        if self.temp_file.is_some() || self.should_use_temp_file() {
            self.ensure_temp_file().write(data);
        } else if !data.is_empty() {
            self.raw_chunks.push(data.to_vec());
        }
        Ok(())
    }

    /// Finishes the stream: flushes the decoder and opens the temp file when the output needs one.
    pub fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let decoded = self.decoder.finish();
        self.append_decoded_text(&decoded);
        if self.should_use_temp_file() {
            self.ensure_temp_file();
        }
    }

    /// The retained tail for display, with the whole output's totals.
    pub fn snapshot(&mut self, options: SnapshotOptions) -> OutputSnapshot {
        let tail_truncation = truncate_tail(
            self.retained_text(),
            TruncationOptions::new(self.max_lines, self.max_bytes),
        );
        let truncated =
            self.total_lines > self.max_lines || self.total_decoded_bytes > self.max_bytes;
        let truncated_by = if truncated {
            tail_truncation
                .truncated_by
                .or(Some(if self.total_decoded_bytes > self.max_bytes {
                    TruncatedBy::Bytes
                } else {
                    TruncatedBy::Lines
                }))
        } else {
            None
        };

        let mut truncation = tail_truncation;
        truncation.truncated = truncated;
        truncation.truncated_by = truncated_by;
        truncation.total_lines = self.total_lines;
        truncation.total_bytes = self.total_decoded_bytes;
        truncation.max_lines = self.max_lines;
        truncation.max_bytes = self.max_bytes;

        if options.persist_if_truncated && truncation.truncated {
            self.ensure_temp_file();
        }

        OutputSnapshot {
            content: truncation.content.clone(),
            truncation,
            full_output_file: self.temp_file.as_ref().map(OutputFileStream::result),
        }
    }

    /// Flushes and closes the temp file. A failed file shows up as `failed` in later snapshots.
    pub fn close_temp_file(&mut self) {
        if let Some(stream) = self.temp_file.as_mut() {
            stream.close();
        }
    }

    /// The complete output, for callers that can take more than the display snapshot.
    ///
    /// Call after [`Self::finish`] and [`Self::close_temp_file`]. Output longer than `max_bytes` raw
    /// bytes keeps its first and last `max_bytes / 2` bytes around an omission marker. When the temp
    /// file could not be saved only the retained tail is left: up to its last `max_bytes` bytes,
    /// behind the same marker when output is missing.
    pub fn read_full_output(&self, max_bytes: usize) -> std::io::Result<FullOutput> {
        let Some(stream) = self.temp_file.as_ref() else {
            let mut joined = Vec::new();
            for chunk in &self.raw_chunks {
                joined.extend_from_slice(chunk);
            }
            return Ok(FullOutput {
                content: String::from_utf8_lossy(&joined).into_owned(),
                truncated: false,
            });
        };
        match stream.result() {
            OutputFileResult::Failed { .. } => Ok(self.read_retained_output(max_bytes)),
            OutputFileResult::Saved { path } => {
                let mut file = std::fs::File::open(&path)?;
                let size = file.metadata()?.len() as usize;
                if size <= max_bytes {
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes)?;
                    return Ok(FullOutput {
                        content: String::from_utf8_lossy(&bytes).into_owned(),
                        truncated: false,
                    });
                }
                let head_bytes = max_bytes / 2;
                let tail_bytes = max_bytes - head_bytes;
                let mut head = vec![0; head_bytes];
                let mut tail = vec![0; tail_bytes];
                file.read_exact(&mut head)?;
                file.seek(SeekFrom::Start((size - tail_bytes) as u64))?;
                file.read_exact(&mut tail)?;
                // Cut at character boundaries: the streaming decode holds back an incomplete
                // trailing sequence, and the tail skips leading continuation bytes.
                let head_text = decode_complete_prefix(&head);
                let mut tail_start = 0;
                while tail_start < tail.len() && (tail[tail_start] & 0xc0) == 0x80 {
                    tail_start += 1;
                }
                let tail_text = String::from_utf8_lossy(&tail[tail_start..]).into_owned();
                let omitted = size - head_bytes - tail_bytes;
                Ok(FullOutput {
                    content: format!(
                        "{head_text}\n\n[... {omitted} bytes omitted ...]\n\n{tail_text}"
                    ),
                    truncated: true,
                })
            }
        }
    }

    /// The bytes of the last line that has not been terminated yet.
    #[must_use]
    pub fn last_line_bytes(&self) -> usize {
        self.current_line_bytes
    }

    /// Counts a decoded piece: totals, the rolling tail, and the line statistics.
    fn append_decoded_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let bytes = text.len();
        self.total_decoded_bytes += bytes;
        self.tail_text.push_str(text);
        self.tail_bytes += bytes;
        if self.tail_bytes > self.max_rolling_bytes * 2 {
            self.trim_tail();
        }

        let mut newlines = 0;
        let mut last_newline = None;
        for (index, _) in text.match_indices('\n') {
            newlines += 1;
            last_newline = Some(index);
        }
        match last_newline {
            None => {
                self.current_line_bytes += bytes;
                self.has_open_line = true;
            }
            Some(index) => {
                self.completed_lines += newlines;
                let tail = &text[index + 1..];
                self.current_line_bytes = tail.len();
                self.has_open_line = !tail.is_empty();
            }
        }
        self.total_lines = self.completed_lines + usize::from(self.has_open_line);
    }

    /// Drops the oldest part of the tail until it fits the rolling window.
    fn trim_tail(&mut self) {
        let text = std::mem::take(&mut self.tail_text);
        let buffer = text.as_bytes();
        if buffer.len() <= self.max_rolling_bytes {
            self.tail_bytes = buffer.len();
            self.tail_text = text;
            return;
        }
        let mut start = buffer.len() - self.max_rolling_bytes;
        while start < buffer.len() && (buffer[start] & 0xc0) == 0x80 {
            start += 1;
        }
        if start > 0 {
            self.tail_starts_at_line_boundary = buffer[start - 1] == b'\n';
        }
        self.tail_text = text[start..].to_owned();
        self.tail_bytes = self.tail_text.len();
    }

    /// The retained tail, for display and as the fallback of [`Self::read_full_output`].
    ///
    /// Clipping drops the partial first line of the tail. When the tail is only the end of one
    /// over-long line plus blank lines, nothing is left, so the tail itself is kept instead.
    fn retained_text(&self) -> &str {
        let clipped = self.snapshot_text();
        if is_blank_line(clipped) {
            &self.tail_text
        } else {
            clipped
        }
    }

    /// The retained tail within the byte window, dropping a partial first line when trimming split
    /// one.
    fn snapshot_text(&self) -> &str {
        if self.tail_starts_at_line_boundary {
            return &self.tail_text;
        }
        match self.tail_text.find('\n') {
            None => &self.tail_text,
            Some(index) => &self.tail_text[index + 1..],
        }
    }

    /// The retained tail within `max_bytes`, marked as truncated only when output is missing.
    fn read_retained_output(&self, max_bytes: usize) -> FullOutput {
        let bytes = self.retained_text().as_bytes();
        let mut kept = bytes;
        if kept.len() > max_bytes {
            let mut start = kept.len() - max_bytes;
            while start < kept.len() && (kept[start] & 0xc0) == 0x80 {
                start += 1;
            }
            kept = &kept[start..];
        }
        let tail = String::from_utf8_lossy(kept).into_owned();
        let omitted = self.total_decoded_bytes.saturating_sub(kept.len());
        if omitted == 0 {
            return FullOutput {
                content: tail,
                truncated: false,
            };
        }
        FullOutput {
            content: format!("[... {omitted} bytes omitted ...]\n\n{tail}"),
            truncated: true,
        }
    }

    /// Whether the output has outgrown the limits and needs a temp file for its full text.
    fn should_use_temp_file(&self) -> bool {
        self.total_raw_bytes > self.max_bytes
            || self.total_decoded_bytes > self.max_bytes
            || self.total_lines > self.max_lines
    }

    /// Opens the temp file on first use and replays the chunks kept for it.
    fn ensure_temp_file(&mut self) -> &mut OutputFileStream {
        if self.temp_file.is_none() {
            let mut stream = create_output_file_stream(&self.temp_file_prefix, ".log");
            let chunks = std::mem::take(&mut self.raw_chunks);
            for chunk in &chunks {
                stream.write(chunk);
            }
            self.temp_file = Some(stream);
        }
        self.temp_file
            .as_mut()
            .expect("the temp file was just created")
    }
}

/// An incremental UTF-8 decoder, the behaviour `TextDecoder` has with `{ stream: true }`.
#[derive(Debug, Default)]
struct Utf8StreamDecoder {
    /// Bytes of a sequence whose remainder has not arrived.
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    fn new() -> Self {
        Self::default()
    }

    /// Decodes what is complete and holds back an incomplete trailing sequence.
    ///
    /// An invalid sequence becomes one U+FFFD each, which is what `TextDecoder` emits; the port
    /// follows the standard's replacement rules rather than failing the stream.
    fn push(&mut self, data: &[u8]) -> String {
        self.pending.extend_from_slice(data);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    out.push_str(text);
                    self.pending.clear();
                    return out;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    out.push_str(
                        std::str::from_utf8(&self.pending[..valid])
                            .expect("the error reports a valid prefix"),
                    );
                    match error.error_len() {
                        Some(length) => {
                            out.push('\u{FFFD}');
                            self.pending.drain(..valid + length);
                        }
                        None => {
                            self.pending.drain(..valid);
                            return out;
                        }
                    }
                }
            }
        }
    }

    /// Decodes the remainder, replacing whatever cannot be decoded.
    fn finish(&mut self) -> String {
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}

/// Decodes the longest prefix of `bytes` that is complete UTF-8, dropping an incomplete tail.
fn decode_complete_prefix(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(error) => std::str::from_utf8(&bytes[..error.valid_up_to()])
            .expect("the error reports a valid prefix")
            .to_owned(),
    }
}
