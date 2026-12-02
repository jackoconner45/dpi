// The read tool: a file's lines with an offset and a limit, or an image as an attachment.
//
// `core/tools/read.ts` (363 lines). Two paths:
//
//   * **Text.** The file is read in chunks, and only the lines that will be shown are kept, so memory
//     does not grow with the file. Selection is by line, `offset` is 1-indexed, and the reply carries
//     either the content or a truncation notice that tells the model exactly how to continue.
//   * **Image.** A file the MIME detector recognizes as an inline image is read as bytes and handed to
//     `processImage` (`utils/image-process.ts`), which normalizes the type, converts what a provider
//     does not accept, resizes to the selected model's profile, and answers the notes the model sees
//     beside the attachment. The reply is one text block plus one image block; when the model takes no
//     image input the details record its id, which the row renderer shows to the user.
//
// ## Why the text path is not simply "read to a string and split"
//
// The original has two selectors and picks between them: `selectLinesFromBuffer` for operations with no
// stream (a remote filesystem) and for unusual ranges (`offset`/`limit` that are not integers, or a
// negative limit), and `selectLinesFromStream` otherwise. The two disagree by design for those unusual
// ranges - the buffer path's array slicing defines them, so `limit: -1` means "all but the last line" -
// so both are ported, with the predicate that chooses between them.
//
// The stream selector's accounting is the delicate part and is ported line for line: `totalLines` is
// the number of *selected* lines, not the file's, and the trailing empty line is dropped the way
// `truncateHead` drops it. Getting that wrong changes the `Use offset=` advice the model follows.

use std::path::Path;
use std::sync::Arc;

use dpi_agent::{AgentToolResult, ToolFailure};
use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::model::ModelImageResizeOptions;
use dpi_ai_core::{
    ConstrainedSampling, ConstrainedSamplingConfig, Extra, ImageContent, JsNumber, JsonObject,
    JsonValue, SchemaStrictness, TextContent,
};

use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolExecuteFn, ToolInvocation};
use crate::extensions::tool_definition::{ToolDefinition, ToolModel};
use crate::mime::detect_supported_image_mime_type_from_file;
use crate::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncatedBy, TruncationOptions, TruncationResult,
    format_size, truncate_head,
};
use crate::typebox::{Schema, optional, required};
use crate::utils::image_process::{ProcessImageOptions, ProcessImageResult, process_image};
use crate::utils::image_resize_core::ImageResizeOptions;

/// The text the system prompt's Available-tools section shows for this tool.
pub const READ_TOOL_SNIPPET: &str = "Read file contents";

/// The Guidelines bullet the tool contributes while it is active.
pub const READ_TOOL_GUIDELINES: [&str; 1] = ["Use read to examine files instead of cat or sed."];

/// The tool's description, as the model reads it.
///
/// The two limits are interpolated exactly as the original does: `2000` lines and `50KB`, because
/// `DEFAULT_MAX_BYTES / 1024` is 50.
#[must_use]
pub fn read_tool_description() -> String {
    format!(
        "Read the contents of a file. Supports text files and images (jpg, png, gif, webp, bmp). Images are sent as attachments. For text files, output is truncated to {DEFAULT_MAX_LINES} lines or {}KB (whichever is hit first). Use offset/limit for large files. When you need the full file, continue with offset until complete.",
        DEFAULT_MAX_BYTES / 1024
    )
}

/// The tool's parameter schema.
#[must_use]
pub fn read_schema() -> Schema {
    Schema::object(vec![
        required(
            "path",
            Schema::string().described("Path to the file to read (relative or absolute)"),
        ),
        optional(
            "offset",
            Schema::number().described("Line number to start reading from (1-indexed)"),
        ),
        optional(
            "limit",
            Schema::number().described("Maximum number of lines to read"),
        ),
    ])
}

/// The tool's output schema: the text for text files, or an image block for codemode's `image()`.
#[must_use]
pub fn read_output_schema() -> Schema {
    Schema::union(vec![
        Schema::string(),
        Schema::object(vec![
            required("type", Schema::literal("image")),
            required("data", Schema::string()),
            required("mimeType", Schema::string()),
            required("note", Schema::string()),
        ]),
    ])
}

/// What the read tool reports as its details, `ReadToolDetails`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadToolDetails {
    /// The truncation that produced the output, when one did.
    pub truncation: Option<TruncationResult>,
    /// The selected model's id when the image was read and the model takes no image input. Shown to
    /// the user only; the model gets the provider's placeholder per request instead.
    pub image_unsupported_by_model: Option<String>,
}

impl ReadToolDetails {
    /// The details as the result carries them.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::new();
        if let Some(truncation) = &self.truncation {
            object.insert("truncation", truncation_to_json(truncation));
        }
        if let Some(model) = &self.image_unsupported_by_model {
            object.insert("imageUnsupportedByModel", model.clone());
        }
        JsonValue::Object(object)
    }

    /// Whether there is anything to report.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.truncation.is_none() && self.image_unsupported_by_model.is_none()
    }
}

/// A truncation result in the shape the original's details carry it.
///
/// The member names are the original's `TruncationResult`, which is spread into the details object
/// rather than renamed, so every field is written and `truncatedBy` is `null` when nothing was cut.
#[must_use]
pub fn truncation_to_json(result: &TruncationResult) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("content", result.content.clone());
    object.insert("truncated", result.truncated);
    object.insert(
        "truncatedBy",
        match result.truncated_by {
            Some(TruncatedBy::Lines) => JsonValue::from("lines"),
            Some(TruncatedBy::Bytes) => JsonValue::from("bytes"),
            None => JsonValue::Null,
        },
    );
    object.insert("totalLines", result.total_lines as u64);
    object.insert("totalBytes", result.total_bytes as u64);
    object.insert("outputLines", result.output_lines as u64);
    object.insert("outputBytes", result.output_bytes as u64);
    object.insert("lastLinePartial", result.last_line_partial);
    object.insert("firstLineExceedsLimit", result.first_line_exceeds_limit);
    object.insert("maxLines", result.max_lines as u64);
    object.insert("maxBytes", result.max_bytes as u64);
    JsonValue::Object(object)
}

/// The file operations the original lets a caller replace, `ReadOperations`.
///
/// `create_read_stream` is separate from `read_file` because the tool prefers the streaming selector
/// whenever the operations offer one; an implementation that can only read whole files leaves it
/// `None` and gets the buffer selector.
pub trait ReadOperations: Send + Sync {
    /// The file's bytes.
    fn read_file(&self, absolute_path: &Path) -> std::io::Result<Vec<u8>>;
    /// Checks that the file is readable.
    fn access(&self, absolute_path: &Path) -> std::io::Result<()>;
    /// The image MIME type, or `None` for a non-image.
    fn detect_image_mime_type(&self, absolute_path: &Path) -> std::io::Result<Option<String>>;
    /// The file's bytes in chunks, when the implementation can stream.
    fn create_read_stream(&self, _absolute_path: &Path) -> Option<ReadStreamFactory> {
        None
    }
}

/// Opens a file's stream, `ReadOperations.createReadStream`.
///
/// A boxed closure rather than a trait method that returns a stream directly, because the original
/// calls it once per read and the stream then owns its own position; the closure carries the path the
/// call was made with.
pub type ReadStreamFactory = Box<dyn Fn() -> std::io::Result<Box<dyn ReadChunks>> + Send + Sync>;

/// A file's chunks, as the streaming selector consumes them.
///
/// A trait rather than an `Iterator<Item = io::Result<Vec<u8>>>` because the selector must decode
/// incrementally and stop early: a `read` that returns `0` means the end.
pub trait ReadChunks: Send {
    /// The next chunk, or an empty vector at the end.
    fn next_chunk(&mut self) -> std::io::Result<Vec<u8>>;
}

/// The local filesystem, `defaultReadOperations`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalReadOperations;

impl ReadOperations for LocalReadOperations {
    fn read_file(&self, absolute_path: &Path) -> std::io::Result<Vec<u8>> {
        std::fs::read(absolute_path)
    }

    fn access(&self, absolute_path: &Path) -> std::io::Result<()> {
        std::fs::OpenOptions::new()
            .read(true)
            .open(absolute_path)
            .map(|_| ())
    }

    fn detect_image_mime_type(&self, absolute_path: &Path) -> std::io::Result<Option<String>> {
        detect_supported_image_mime_type_from_file(absolute_path)
            .map(|detected| detected.map(str::to_owned))
    }

    fn create_read_stream(&self, absolute_path: &Path) -> Option<ReadStreamFactory> {
        let absolute_path = absolute_path.to_path_buf();
        Some(Box::new(move || {
            // `fsOpen(path, "r")` then `handle.stat()`: a regular file is read up to the size it had
            // when opened, so text appended during the read is not counted and a growing file still
            // ends; anything else (a `/proc` file reporting size 0) is read to EOF.
            let file = std::fs::File::open(&absolute_path)?;
            let length = if file.metadata()?.is_file() {
                match file.metadata()?.len() {
                    0 => None,
                    size => Some(size),
                }
            } else {
                None
            };
            Ok(Box::new(FileChunks {
                file,
                remaining: length,
            }) as Box<dyn ReadChunks>)
        }))
    }
}

/// A local file read in 64 KB chunks.
struct FileChunks {
    file: std::fs::File,
    /// Bytes still to read, or `None` to read to EOF.
    remaining: Option<u64>,
}

impl ReadChunks for FileChunks {
    fn next_chunk(&mut self) -> std::io::Result<Vec<u8>> {
        use std::io::Read as _;
        if self.remaining == Some(0) {
            return Ok(Vec::new());
        }
        let mut buffer = vec![0u8; 64 * 1024];
        let wanted = match self.remaining {
            Some(remaining) => buffer.len().min(remaining as usize),
            None => buffer.len(),
        };
        let read = self.file.read(&mut buffer[..wanted])?;
        buffer.truncate(read);
        if let Some(remaining) = self.remaining.as_mut() {
            *remaining -= read as u64;
        }
        Ok(buffer)
    }
}

/// Options a caller may pass, `ReadToolOptions`.
#[derive(Default)]
pub struct ReadToolOptions {
    /// Whether to auto-resize images. Default: true.
    pub auto_resize_images: Option<bool>,
    /// The resize profile used when the call has no model metadata, `resizeOptions`.
    ///
    /// A session supplies the selected model's profile through the tool context, which wins; this is
    /// the fallback for a tool run outside a session, as the original's `?? fallbackResizeOptions`.
    pub resize_options: Option<ModelImageResizeOptions>,
    /// Custom operations. Default: the local filesystem.
    pub operations: Option<Arc<dyn ReadOperations>>,
}

impl std::fmt::Debug for ReadToolOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReadToolOptions")
            .field("auto_resize_images", &self.auto_resize_images)
            .field("resize_options", &self.resize_options)
            .field("operations", &self.operations.is_some())
            .finish()
    }
}

/// The lines a read selected, with the file's line count.
struct SelectedLines {
    /// The file's line count, by `text.split("\n").length`.
    total_file_lines: usize,
    /// What truncation made of the selected lines.
    truncation: TruncationResult,
    /// The bytes of the first selected line, for the notice when it alone exceeds the limit.
    first_line_bytes: usize,
}

/// Whether a range can be streamed, `isStreamableRange`.
///
/// A fractional or negative limit keeps the whole-file path, whose array slicing defines what it
/// selects - `limit: -1` is "all lines but the last" there, and the streaming selector has no such
/// notion. A fractional offset does too, for the same reason.
#[must_use]
pub fn is_streamable_range(offset: Option<f64>, limit: Option<f64>) -> bool {
    let offset_ok = offset.is_none_or(|value| value.fract() == 0.0 && value.is_finite());
    let limit_ok =
        limit.is_none_or(|value| value.fract() == 0.0 && value.is_finite() && value >= 0.0);
    offset_ok && limit_ok
}

/// `Array.prototype.slice`'s index rule: `ToIntegerOrInfinity`, with a negative value counting from
/// the end and the result clamped to `[0, length]`.
///
/// This is not `usize` arithmetic: `limit: -1` reaches here as a negative end, and a fractional
/// `offset` as a fractional start, and both have a meaning the original relies on.
fn js_slice_index(value: f64, length: usize) -> usize {
    let integer = if value.is_nan() { 0.0 } else { value.trunc() };
    if integer < 0.0 {
        let from_end = length as f64 + integer;
        return from_end.max(0.0) as usize;
    }
    integer.min(length as f64) as usize
}

/// Selects lines from a whole file in memory, `selectLinesFromBuffer`.
///
/// `start_line` and the end are the original's numbers, not indices: a fractional `limit` slices at a
/// fractional end, which `Array.prototype.slice` truncates, and a fractional `offset` does the same.
fn select_lines_from_buffer(buffer: &[u8], start_line: f64, limit: Option<f64>) -> SelectedLines {
    let content = String::from_utf8_lossy(buffer);
    let all_lines: Vec<&str> = content.split('\n').collect();
    let end_line = limit.map(|limit| (start_line + limit).min(all_lines.len() as f64));
    let start = js_slice_index(start_line, all_lines.len());
    let end = end_line.map_or(all_lines.len(), |end| js_slice_index(end, all_lines.len()));
    let joined = all_lines[start.min(end)..end].join("\n");
    let truncation = truncate_head(&joined, TruncationOptions::default());
    let first_line_bytes = if truncation.first_line_exceeds_limit {
        all_lines.get(start).map_or(0, |line| line.len())
    } else {
        0
    };
    SelectedLines {
        total_file_lines: all_lines.len(),
        truncation,
        first_line_bytes,
    }
}

/// An incremental UTF-8 decoder, `new TextDecoder("utf-8", { ignoreBOM: true })`.
///
/// `ignoreBOM: true` keeps a leading byte order mark instead of removing it, which is what
/// `Buffer.toString("utf-8")` does as well; the two selectors therefore agree on the first line. An
/// invalid sequence becomes one U+FFFD per the standard's replacement rules.
#[derive(Default)]
struct StreamDecoder {
    pending: Vec<u8>,
}

impl StreamDecoder {
    /// Decodes what is complete, holding back an incomplete trailing sequence.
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

    /// Decodes the remainder.
    fn finish(&mut self) -> String {
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}

/// The state `selectLinesFromStream` carries between chunks.
///
/// The original keeps these in closure variables; a struct makes the same state explicit, which matters
/// because every one of them is read across a chunk boundary: a line can span two chunks, and the
/// selection's byte count is accumulated per chunk.
struct StreamSelection {
    start_line: usize,
    end_line: f64,
    stored_lines: Vec<String>,
    stored_bytes: usize,
    stored_past_caps: bool,
    line: usize,
    selected_lines: usize,
    selected_bytes: usize,
    first_line_bytes: usize,
    last_line_empty: bool,
    /// The selected line being read: its text while it is stored.
    pieces: Option<String>,
    line_bytes: usize,
    line_has_text: bool,
}

impl StreamSelection {
    /// A selection starting at `start_line` for at most `limit` lines.
    fn new(start_line: usize, limit: Option<f64>) -> Self {
        Self {
            start_line,
            end_line: match limit {
                None => f64::INFINITY,
                Some(limit) => start_line as f64 + limit,
            },
            stored_lines: Vec::new(),
            stored_bytes: 0,
            stored_past_caps: false,
            line: 0,
            selected_lines: 0,
            selected_bytes: 0,
            first_line_bytes: 0,
            last_line_empty: true,
            pieces: Some(String::new()),
            line_bytes: 0,
            line_has_text: false,
        }
    }

    /// Whether `line` is one of the selected lines.
    fn selected(&self) -> bool {
        (self.line as f64) >= self.start_line as f64 && (self.line as f64) < self.end_line
    }

    /// Adds `text[start..end]` to the line being read.
    fn append_to_line(&mut self, text: &str, start: usize, end: usize) {
        self.line_has_text = true;
        let piece = slice_units(text, start, end).to_owned();
        // A line over the byte cap is never shown, and a first line over it is only measured: never
        // store all of a 1 GB line.
        if let Some(pieces) = self.pieces.as_mut() {
            if self.line_bytes <= DEFAULT_MAX_BYTES {
                pieces.push_str(&piece);
            }
        }
        self.line_bytes += piece.len();
    }

    /// Ends the line being read, storing it when it is selected.
    fn finish_line(&mut self) {
        if let Some(pieces) = self.pieces.as_mut() {
            if self.selected_lines == 0 {
                self.first_line_bytes = self.line_bytes;
            }
            // Storing continues one line past the caps: `truncateHead` ignores a trailing empty line, so
            // the line after the cap must be present for it to decide truncation as for the full text.
            if self.stored_lines.len() > DEFAULT_MAX_LINES || self.stored_bytes > DEFAULT_MAX_BYTES
            {
                self.stored_past_caps = true;
            }
            let text = std::mem::take(pieces);
            self.stored_bytes += text.len() + usize::from(!self.stored_lines.is_empty());
            self.stored_lines.push(text);
        }
        self.selected_lines += 1;
        self.last_line_empty = !self.line_has_text;
        self.pieces = if self.stored_past_caps {
            None
        } else {
            Some(String::new())
        };
        self.line_bytes = 0;
        self.line_has_text = false;
    }

    /// Consumes one decoded chunk.
    fn select(&mut self, text: &str) {
        let mut position = 0;
        // Where the selected text of this chunk starts, measured as the joined lines' size.
        let mut selection_start: Option<usize> = None;
        loop {
            let selected = self.selected();
            if selected && selection_start.is_none() {
                selection_start = Some(position);
            }
            let newline = index_of_in_units(text, "\n", position);
            let end = newline.unwrap_or_else(|| units_of(text));
            if selected && end > position {
                self.append_to_line(text, position, end);
            }
            let Some(newline) = newline else { break };
            if selected {
                self.finish_line();
                if (self.line as f64) + 1.0 == self.end_line {
                    let from = selection_start.unwrap_or(position);
                    self.selected_bytes += slice_units(text, from, newline).len();
                    selection_start = None;
                }
            }
            self.line += 1;
            position = newline + 1;
        }
        if let Some(from) = selection_start {
            self.selected_bytes += slice_units(text, from, units_of(text)).len();
        }
    }

    /// Ends the final line when the file had no trailing newline, then reports the selection.
    fn finish(mut self) -> SelectedLines {
        if (self.line as f64) >= self.start_line as f64 && (self.line as f64) < self.end_line {
            self.finish_line();
        }
        let joined = self.stored_lines.join("\n");
        let mut truncation = truncate_head(&joined, TruncationOptions::default());
        // `truncateHead`'s counts are for the joined selected lines, which drop a trailing empty line.
        truncation.total_lines = if self.selected_bytes == 0 {
            0
        } else {
            self.selected_lines - usize::from(self.last_line_empty)
        };
        truncation.total_bytes = self.selected_bytes;
        SelectedLines {
            total_file_lines: self.line + 1,
            truncation,
            first_line_bytes: self.first_line_bytes,
        }
    }
}

/// Selects lines from a stream, `selectLinesFromStream`.
///
/// Only the lines `truncate_head` can show are stored; the rest are counted, so memory does not grow
/// with the file. The counts are the original's, including the detail that `total_lines` is the selected
/// line count with `truncateHead`'s trailing-empty-line rule, which is what makes the `Use offset=`
/// advice right.
fn select_lines_from_stream(
    mut chunks: Box<dyn ReadChunks>,
    start_line: usize,
    limit: Option<f64>,
    signal: &dpi_ai_core::CancelToken,
) -> Result<SelectedLines, ToolFailure> {
    let mut decoder = StreamDecoder::default();
    let mut selection = StreamSelection::new(start_line, limit);
    loop {
        // Leaving the loop closes the stream.
        if signal.is_cancelled() {
            return Err(ToolFailure::new("Operation aborted"));
        }
        let chunk = chunks
            .next_chunk()
            .map_err(|error| ToolFailure::new(error.to_string()))?;
        if chunk.is_empty() {
            break;
        }
        let decoded = decoder.push(&chunk);
        selection.select(&decoded);
    }
    let tail = decoder.finish();
    selection.select(&tail);
    Ok(selection.finish())
}

/// The number of UTF-16 code units in `text`, which is what `String.prototype.length` counts.
fn units_of(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The byte offset of a UTF-16 offset, clamped to the text's end.
fn byte_at(text: &str, unit: usize) -> usize {
    let mut counted = 0;
    for (offset, character) in text.char_indices() {
        if counted >= unit {
            return offset;
        }
        counted += character.len_utf16();
    }
    text.len()
}

/// `text.split(start, end)` by UTF-16 offsets.
fn slice_units(text: &str, start: usize, end: usize) -> &str {
    let from = byte_at(text, start);
    let to = byte_at(text, end);
    if to <= from {
        return "";
    }
    &text[from..to]
}

/// `text.indexOf(needle, from)` in UTF-16 units.
fn index_of_in_units(text: &str, needle: &str, from: usize) -> Option<usize> {
    let start = byte_at(text, from);
    text.get(start..)
        .and_then(|rest| rest.find(needle))
        .map(|index| units_of(&text[..start + index]))
}

/// The text a read returns, `toReadOutput`.
///
/// The original's parametric type erases to "the text for a text file, the image block for an image";
/// the structured form codemode's `image()` accepts is the image block's payload with the note beside
/// it, and the plain text otherwise. The note is the first text block, which for an image is the
/// `Read image file [...]` line plus its hints.
#[must_use]
pub fn to_read_output(content: &[UserContentBlock]) -> JsonValue {
    let text = content
        .iter()
        .find_map(|block| match block {
            UserContentBlock::Text(text) => Some(text.text.clone()),
            UserContentBlock::Image(_) => None,
        })
        .unwrap_or_default();
    let image = content.iter().find_map(|block| match block {
        UserContentBlock::Image(image) => Some(image),
        UserContentBlock::Text(_) => None,
    });
    match image {
        Some(image) => {
            let mut object = JsonObject::new();
            object.insert("type", "image");
            object.insert("data", image.data.clone());
            object.insert("mimeType", image.mime_type.clone());
            object.insert("note", text);
            JsonValue::Object(object)
        }
        None => JsonValue::from(text),
    }
}

/// The image branch: the attachment and its note, or the note that replaces it, `read.ts`'s
/// `mimeType` arm.
///
/// `processImage` answers either the bytes to attach (with the notes the model should see) or one
/// omission message, which becomes the whole reply. The details carry the selected model's id only
/// when the image was kept and the model takes no image input: the model itself gets the provider
/// bridge's placeholder per request, so the stored result stays right after a model switch.
fn read_image_content(
    bytes: &[u8],
    mime_type: &str,
    auto_resize_images: bool,
    resize_profile: Option<&ModelImageResizeOptions>,
    model: Option<&ToolModel>,
) -> (Vec<UserContentBlock>, ReadToolDetails) {
    let options = ProcessImageOptions {
        auto_resize_images: Some(auto_resize_images),
        // The profile the caller resolved: the selected model's, or the tool's fallback.
        resize_options: resize_profile.map(ImageResizeOptions::from_profile),
    };
    match process_image(bytes, mime_type, Some(&options)) {
        ProcessImageResult::Err { message } => (
            vec![UserContentBlock::Text(TextContent::new(format!(
                "Read image file [{mime_type}]\n{message}"
            )))],
            ReadToolDetails::default(),
        ),
        ProcessImageResult::Ok {
            data,
            mime_type: processed_mime_type,
            hints,
        } => {
            let mut text_note = format!("Read image file [{processed_mime_type}]");
            if !hints.is_empty() {
                text_note.push('\n');
                text_note.push_str(&hints.join("\n"));
            }
            let details = match model {
                Some(model) if !model.accepts_image_input() => ReadToolDetails {
                    truncation: None,
                    image_unsupported_by_model: Some(model.id.clone()),
                },
                _ => ReadToolDetails::default(),
            };
            (
                vec![
                    UserContentBlock::Text(TextContent::new(text_note)),
                    UserContentBlock::Image(ImageContent::new(data, processed_mime_type)),
                ],
                details,
            )
        }
    }
}

/// Runs the tool's body.
pub async fn execute_read(
    cwd: &str,
    operations: &dyn ReadOperations,
    auto_resize_images: bool,
    fallback_resize_options: Option<&ModelImageResizeOptions>,
    invocation: ToolInvocation,
) -> Result<AgentToolResult, ToolFailure> {
    let path = invocation
        .arguments
        .get("path")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_owned();
    let offset = invocation
        .arguments
        .get("offset")
        .and_then(|value| value.as_number())
        .map(|number| number.get());
    let limit = invocation
        .arguments
        .get("limit")
        .and_then(|value| value.as_number())
        .map(|number| number.get());
    let signal = invocation.signal.clone();
    if signal.is_cancelled() {
        return Err(ToolFailure::new("Operation aborted"));
    }
    let effective_cwd = invocation
        .context
        .as_ref()
        .map_or_else(|| cwd.to_owned(), |context| context.cwd().to_owned());
    // `resolveReadPathAsync`: the exact path when it exists, otherwise the macOS spellings of the
    // name the shell may have rewritten. The crate has one resolver for both entry points, so this is
    // the synchronous one.
    let absolute_path = crate::path_utils::resolve_read_path(&path, &effective_cwd);
    let absolute = Path::new(&absolute_path);

    operations
        .access(absolute)
        .map_err(|error| fs_read_failure(&absolute_path, &error))?;
    let mime_type = operations.detect_image_mime_type(absolute).unwrap_or(None);
    let model = invocation
        .context
        .as_ref()
        .and_then(|context| context.selected_model());

    let (content, details) = match mime_type {
        Some(mime_type) => {
            // Read image as binary: the detector said these bytes are an inline image type, so the
            // pipeline decides the rest - normalize, convert, resize, and the notes beside it.
            let bytes = operations
                .read_file(absolute)
                .map_err(|error| fs_read_failure(&absolute_path, &error))?;
            // `ctx?.model?.inputLimits?.images?.resize ?? fallbackResizeOptions`: the selected
            // model's profile wins, and a call with no model uses the tool's own.
            let resize_profile = model
                .and_then(ToolModel::image_resize_profile)
                .or(fallback_resize_options);
            read_image_content(
                &bytes,
                &mime_type,
                auto_resize_images,
                resize_profile,
                model,
            )
        }
        None => {
            // Convert the 1-indexed offset to 0-indexed line access. Both values stay numbers: a
            // fractional offset reaches the buffer selector, whose slicing truncates it, and it is
            // printed in the notices as the number it is.
            let start_line = match offset {
                Some(offset) => (offset - 1.0).max(0.0),
                None => 0.0,
            };
            let start_line_display = JsNumber::new(start_line + 1.0).to_json_text();
            let streamable = is_streamable_range(offset, limit);
            let selected = match (operations.create_read_stream(absolute), streamable) {
                (Some(open), true) => {
                    let chunks = open().map_err(|error| fs_read_failure(&absolute_path, &error))?;
                    select_lines_from_stream(chunks, start_line as usize, limit, &signal)?
                }
                _ => {
                    let buffer = operations
                        .read_file(absolute)
                        .map_err(|error| fs_read_failure(&absolute_path, &error))?;
                    select_lines_from_buffer(&buffer, start_line, limit)
                }
            };
            if signal.is_cancelled() {
                return Err(ToolFailure::new("Operation aborted"));
            }
            if start_line >= selected.total_file_lines as f64 {
                return Err(ToolFailure::new(format!(
                    "Offset {} is beyond end of file ({} lines total)",
                    JsNumber::new(offset.unwrap_or(0.0)).to_json_text(),
                    selected.total_file_lines
                )));
            }
            let truncation = &selected.truncation;
            // A user-specified limit is honored before truncation.
            // `Math.min(startLine + limit, totalFileLines) - startLine`, as numbers.
            let user_limited_lines = limit.map(|limit| {
                (start_line + limit).min(selected.total_file_lines as f64) - start_line
            });
            let mut details = ReadToolDetails::default();
            let output_text = if truncation.first_line_exceeds_limit {
                // The first line alone exceeds the byte limit: point the model at a shell fallback.
                let first_line_size = format_size(selected.first_line_bytes);
                details.truncation = Some(truncation.clone());
                format!(
                    "[Line {start_line_display} is {first_line_size}, exceeds {} limit. Use bash: sed -n '{start_line_display}p' {} | head -c {}]",
                    format_size(DEFAULT_MAX_BYTES),
                    path,
                    DEFAULT_MAX_BYTES
                )
            } else if truncation.truncated {
                let end_line_display = start_line + 1.0 + truncation.output_lines as f64 - 1.0;
                let end_line_display = JsNumber::new(end_line_display).to_json_text();
                let next_offset =
                    JsNumber::new(start_line + truncation.output_lines as f64 + 1.0).to_json_text();
                details.truncation = Some(truncation.clone());
                if truncation.truncated_by == Some(TruncatedBy::Lines) {
                    format!(
                        "{}\n\n[Showing lines {start_line_display}-{end_line_display} of {}. Use offset={next_offset} to continue.]",
                        truncation.content, selected.total_file_lines
                    )
                } else {
                    format!(
                        "{}\n\n[Showing lines {start_line_display}-{end_line_display} of {} ({} limit). Use offset={next_offset} to continue.]",
                        truncation.content,
                        selected.total_file_lines,
                        format_size(DEFAULT_MAX_BYTES)
                    )
                }
            } else if let Some(user_limited_lines) = user_limited_lines {
                if start_line + user_limited_lines < selected.total_file_lines as f64 {
                    let remaining = JsNumber::new(
                        selected.total_file_lines as f64 - (start_line + user_limited_lines),
                    )
                    .to_json_text();
                    let next_offset =
                        JsNumber::new(start_line + user_limited_lines + 1.0).to_json_text();
                    format!(
                        "{}\n\n[{remaining} more lines in file. Use offset={next_offset} to continue.]",
                        truncation.content
                    )
                } else {
                    truncation.content.clone()
                }
            } else {
                truncation.content.clone()
            };
            (
                vec![UserContentBlock::Text(TextContent::new(output_text))],
                details,
            )
        }
    };

    let mut result = AgentToolResult {
        content: content.clone(),
        details: if details.is_empty() {
            None
        } else {
            Some(details.to_json())
        },
        ..AgentToolResult::default()
    };
    result.structured_content = Some(to_read_output(&content));
    Ok(result)
}

/// The failure a filesystem error reports, which is the original's thrown `error.message`.
///
/// Node's message has the shape `<CODE>: <strerror text>, <syscall> '<path>'`, and the tool reads it
/// back verbatim, so the two codes a read can produce here are spelled out. The syscall differs by
/// where it failed: `access` for the readability check and `read` for the file itself.
fn fs_read_failure(path: &str, error: &std::io::Error) -> ToolFailure {
    let (code, message) = match error.kind() {
        std::io::ErrorKind::NotFound => ("ENOENT", "no such file or directory"),
        std::io::ErrorKind::PermissionDenied => ("EACCES", "permission denied"),
        std::io::ErrorKind::IsADirectory => ("EISDIR", "illegal operation on a directory"),
        _ => return ToolFailure::new(error.to_string()),
    };
    let syscall = if error.kind() == std::io::ErrorKind::IsADirectory {
        "read"
    } else {
        "access"
    };
    ToolFailure::new(format!("{code}: {message}, {syscall} '{path}'"))
}

/// The read tool as an extension declares it, `createReadToolDefinition`.
#[must_use]
pub fn create_read_tool_definition(cwd: &str, options: ReadToolOptions) -> ExecutableTool {
    let auto_resize_images = options.auto_resize_images.unwrap_or(true);
    let fallback_resize_options = options.resize_options;
    let operations = options
        .operations
        .unwrap_or_else(|| Arc::new(LocalReadOperations));
    let definition = {
        let mut definition = ToolDefinition::new("read", read_tool_description(), read_schema());
        definition.prompt_snippet = Some(READ_TOOL_SNIPPET.to_owned());
        definition.prompt_guidelines = READ_TOOL_GUIDELINES
            .iter()
            .map(|line| (*line).to_owned())
            .collect();
        definition.output_schema = Some(read_output_schema());
        definition.constrained_sampling = Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: SchemaStrictness::Prefer,
                extra: Extra::new(),
            },
        ));
        definition
    };
    let cwd = cwd.to_owned();
    let execute: ToolExecuteFn = Arc::new(move |invocation| {
        let operations = Arc::clone(&operations);
        let cwd = cwd.clone();
        let fallback_resize_options = fallback_resize_options.clone();
        Box::pin(async move {
            execute_read(
                &cwd,
                operations.as_ref(),
                auto_resize_images,
                fallback_resize_options.as_ref(),
                invocation,
            )
            .await
        })
    });
    ExecutableTool::new(definition, execute)
}

/// The tool the runtime executes, `createReadTool`.
#[must_use]
pub fn create_read_tool(cwd: &str, options: ReadToolOptions) -> Arc<dyn dpi_agent::AgentTool> {
    create_read_tool_definition(cwd, options).into_agent_tool()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer_select(content: &str, start: f64, limit: Option<f64>) -> (String, usize) {
        let selected = select_lines_from_buffer(content.as_bytes(), start, limit);
        (selected.truncation.content, selected.total_file_lines)
    }

    #[test]
    fn the_streamable_range_predicate_follows_the_original() {
        assert!(is_streamable_range(None, None));
        assert!(is_streamable_range(Some(1.0), Some(2.0)));
        assert!(is_streamable_range(Some(1.0), Some(0.0)));
        // A negative or fractional limit keeps the buffer path, whose slicing gives it a meaning.
        assert!(!is_streamable_range(None, Some(-1.0)));
        assert!(!is_streamable_range(None, Some(1.5)));
        assert!(!is_streamable_range(Some(1.5), None));
    }

    #[test]
    fn buffer_selection_counts_lines_the_way_split_does() {
        // `"a\nb\nc\n".split("\n")` is four lines, the last empty, so an untruncated selection from
        // the start keeps the trailing newline. The fixture's `whole` case records the same for a real
        // file: `one\ntwo\nthree\n` comes back unchanged.
        assert_eq!(
            buffer_select("a\nb\nc\n", 0.0, None),
            ("a\nb\nc\n".to_owned(), 4)
        );
        assert_eq!(
            buffer_select("a\nb\nc\n", 1.0, None),
            ("b\nc\n".to_owned(), 4)
        );
        assert_eq!(
            buffer_select("a\nb\nc\n", 1.0, Some(1.0)),
            ("b".to_owned(), 4)
        );
        // `limit: -1` is array slicing: every line but the last one.
        assert_eq!(
            buffer_select("a\nb\nc", 0.0, Some(-1.0)),
            ("a\nb".to_owned(), 3)
        );
        assert_eq!(buffer_select("", 0.0, None), ("".to_owned(), 1));
        // A fractional limit slices at its truncated end, and a fractional offset at its truncated
        // start, which is `Array.prototype.slice`'s index rule.
        assert_eq!(
            buffer_select("x\ny\nz\nw\n", 0.0, Some(2.7)),
            ("x\ny".to_owned(), 5)
        );
        assert_eq!(
            buffer_select("x\ny\nz\nw\n", 1.5, Some(2.0)),
            ("y\nz".to_owned(), 5)
        );
    }

    #[test]
    fn streaming_and_buffer_selection_agree_on_an_ordinary_range() {
        let content = "a\nb\nc\n";
        let buffer = select_lines_from_buffer(content.as_bytes(), 1.0, Some(1.0));
        let chunks = Box::new(SliceChunks {
            data: content.as_bytes().to_vec(),
            position: 0,
            chunk: 2,
        });
        let streamed =
            select_lines_from_stream(chunks, 1, Some(1.0), &dpi_ai_core::CancelToken::new())
                .expect("a selection");
        assert_eq!(streamed.truncation.content, buffer.truncation.content);
        assert_eq!(streamed.total_file_lines, buffer.total_file_lines);
        assert_eq!(streamed.truncation.total_lines, 1);
    }

    #[test]
    fn a_split_utf8_character_is_held_back_by_the_stream_decoder() {
        let content = "héllo\n";
        let chunks = Box::new(SliceChunks {
            data: content.as_bytes().to_vec(),
            position: 0,
            chunk: 1,
        });
        let streamed = select_lines_from_stream(chunks, 0, None, &dpi_ai_core::CancelToken::new())
            .expect("a selection");
        // The file's own trailing newline is part of the selected text, as the buffer selector's
        // `join("\n")` over four split lines also produces.
        assert_eq!(streamed.truncation.content, "héllo\n");
        assert_eq!(streamed.truncation.total_lines, 1);
    }

    /// A stream over a byte slice, in fixed-size chunks.
    struct SliceChunks {
        data: Vec<u8>,
        position: usize,
        chunk: usize,
    }

    impl ReadChunks for SliceChunks {
        fn next_chunk(&mut self) -> std::io::Result<Vec<u8>> {
            if self.position >= self.data.len() {
                return Ok(Vec::new());
            }
            let end = (self.position + self.chunk).min(self.data.len());
            let chunk = self.data[self.position..end].to_vec();
            self.position = end;
            Ok(chunk)
        }
    }
}
