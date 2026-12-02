// Truncating tool output to the two limits a model's context can afford.
//
// `core/tools/truncate.ts`. Truncation is decided by lines and by bytes independently, and whichever
// is hit first wins; a partial line is never returned except at the tail, where the end of one
// over-long line is kept so the output is not empty.
//
// ## Language differences that matter
//
//   * **Lengths are UTF-16 code units.** `sliceHead`, `sliceTail` and `truncateLine` are specified in
//     them, so a character outside the basic plane counts as two. Lengths here are computed the same
//     way; Rust cannot hold a lone surrogate, so "never split a pair" is "never split a character".
//   * **Bytes are UTF-8 bytes.** `Buffer.byteLength(content, "utf-8")` is `str::len`.
//   * **`formatSize` uses `toFixed(1)`**, which rounds a tie away from zero; Rust's `{:.1}` rounds
//     to even, so the rounding is done here.
//   * **Blank means `String.prototype.trim`-empty.** It removes the byte order mark as well, which
//     `str::trim` does not; the one code point `str::trim` removes and `trim` keeps is U+0085.

use crate::text::is_js_whitespace;

/// The line limit used when the caller names none.
pub const DEFAULT_MAX_LINES: usize = 2000;

/// The byte limit used when the caller names none: 50 KB.
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;

/// The longest grep match line, in characters, before it is cut.
pub const GREP_MAX_LINE_LENGTH: usize = 500;

/// Which limit stopped the truncation, or `None` when nothing was cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TruncatedBy {
    /// The line limit.
    Lines,
    /// The byte limit.
    Bytes,
}

/// What a truncation produced, and what the original content was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TruncationResult {
    /// The kept content.
    pub content: String,
    /// Whether anything was cut.
    pub truncated: bool,
    /// Which limit was hit, or `None`.
    pub truncated_by: Option<TruncatedBy>,
    /// Lines in the original content.
    pub total_lines: usize,
    /// Bytes in the original content.
    pub total_bytes: usize,
    /// Complete lines in the kept content.
    pub output_lines: usize,
    /// Bytes in the kept content.
    pub output_bytes: usize,
    /// Whether the kept content starts with the end of an over-long line, possibly followed by
    /// blank lines. Only tail truncation produces this.
    pub last_line_partial: bool,
    /// Whether the first line alone exceeded the byte limit. Only head truncation produces this.
    pub first_line_exceeds_limit: bool,
    /// The line limit that was applied.
    pub max_lines: usize,
    /// The byte limit that was applied.
    pub max_bytes: usize,
}

/// The limits a caller imposes; an absent one takes the default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TruncationOptions {
    /// Maximum lines, or [`DEFAULT_MAX_LINES`].
    pub max_lines: Option<usize>,
    /// Maximum bytes, or [`DEFAULT_MAX_BYTES`].
    pub max_bytes: Option<usize>,
}

impl TruncationOptions {
    /// Limits with both values given.
    #[must_use]
    pub fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            max_lines: Some(max_lines),
            max_bytes: Some(max_bytes),
        }
    }
}

/// One grep match line, cut to the character limit when it was too long.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TruncatedLine {
    /// The line to show: the original, or its head plus `... [truncated]`.
    pub text: String,
    /// Whether the line was cut.
    pub was_truncated: bool,
}

/// Formats a byte count as `123B`, `12.3KB` or `1.2MB`.
#[must_use]
pub fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    if bytes < 1024 * 1024 {
        return format_tenths(bytes as f64 / 1024.0, "KB");
    }
    format_tenths(bytes as f64 / (1024.0 * 1024.0), "MB")
}

/// Formats a value with one decimal, rounding a tie away from zero as `toFixed(1)` does.
///
/// The byte ratios that reach here are dyadic (`bytes / 2^n`), so `value * 10` is exact in binary
/// and one rounding reproduces the original's decimal answer.
fn format_tenths(value: f64, unit: &str) -> String {
    let tenths = (value * 10.0).round() as i64;
    format!("{}.{}{unit}", tenths / 10, (tenths % 10).abs())
}

/// Keeps the first `max_lines` lines and `max_bytes` bytes, whichever is hit first.
///
/// A line that does not fit whole is dropped rather than cut. When the first line alone is larger
/// than the byte limit the result is empty and `first_line_exceeds_limit` is set, because a partial
/// first line would read as content that is not there.
#[must_use]
pub fn truncate_head(content: &str, options: TruncationOptions) -> TruncationResult {
    let max_lines = options.max_lines.unwrap_or(DEFAULT_MAX_LINES);
    let max_bytes = options.max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
    let total_bytes = content.len();
    let lines = split_lines_for_counting(content);
    let total_lines = lines.len();

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return whole(content, total_lines, total_bytes, max_lines, max_bytes);
    }

    let first_line_bytes = lines.first().map_or(0, |line| line.len());
    if first_line_bytes > max_bytes {
        return TruncationResult {
            content: String::new(),
            truncated: true,
            truncated_by: Some(TruncatedBy::Bytes),
            total_lines,
            total_bytes,
            output_lines: 0,
            output_bytes: 0,
            last_line_partial: false,
            first_line_exceeds_limit: true,
            max_lines,
            max_bytes,
        };
    }

    let mut kept: Vec<&str> = Vec::new();
    let mut kept_bytes = 0;
    let mut truncated_by = TruncatedBy::Lines;
    for (index, line) in lines.iter().enumerate().take(max_lines) {
        // The newline that precedes every line but the first is part of its cost.
        let line_bytes = line.len() + if index > 0 { 1 } else { 0 };
        if kept_bytes + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            break;
        }
        kept.push(line);
        kept_bytes += line_bytes;
    }
    if kept.len() >= max_lines && kept_bytes <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }

    let content = kept.join("\n");
    TruncationResult {
        output_lines: kept.len(),
        output_bytes: content.len(),
        content,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// Keeps the last `max_lines` lines and `max_bytes` bytes, whichever is hit first.
///
/// This is the shape bash output needs: errors and final results are at the end. When the last line
/// alone is over the byte limit its tail is kept, so the result is the end of that line rather than
/// the blank lines after it.
#[must_use]
pub fn truncate_tail(content: &str, options: TruncationOptions) -> TruncationResult {
    let max_lines = options.max_lines.unwrap_or(DEFAULT_MAX_LINES);
    let max_bytes = options.max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
    let total_bytes = content.len();
    let lines = split_lines_for_counting(content);
    let total_lines = lines.len();

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return whole(content, total_lines, total_bytes, max_lines, max_bytes);
    }

    let mut kept: Vec<String> = Vec::new();
    let mut kept_bytes = 0;
    let mut truncated_by = TruncatedBy::Lines;
    let mut last_line_partial = false;
    let mut index = lines.len();
    while index > 0 && kept.len() < max_lines {
        index -= 1;
        let line = lines[index];
        let separator = if kept.is_empty() { 0 } else { 1 };
        let line_bytes = line.len() + separator;
        if kept_bytes + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            let remaining = max_bytes as i64 - kept_bytes as i64 - separator as i64;
            let only_blank_lines_after = kept.is_empty()
                || (!is_blank_line(line)
                    && kept.iter().all(|kept_line| is_blank_line(kept_line))
                    && remaining > 0);
            if only_blank_lines_after {
                let partial = truncate_string_to_bytes_from_end(line, remaining.max(0) as usize);
                kept_bytes += separator + partial.len();
                kept.push(partial);
                last_line_partial = true;
            }
            break;
        }
        kept.push(line.to_owned());
        kept_bytes += line_bytes;
    }
    if kept.len() >= max_lines && kept_bytes <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }
    kept.reverse();

    let content = kept.join("\n");
    TruncationResult {
        output_lines: kept.len(),
        output_bytes: content.len(),
        content,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        last_line_partial,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// Cuts a single line to `max_chars` UTF-16 code units and marks the cut.
#[must_use]
pub fn truncate_line(line: &str, max_chars: usize) -> TruncatedLine {
    if utf16_len(line) <= max_chars {
        return TruncatedLine {
            text: line.to_owned(),
            was_truncated: false,
        };
    }
    TruncatedLine {
        text: format!("{}... [truncated]", slice_head(line, max_chars)),
        was_truncated: true,
    }
}

/// The first `max_units` UTF-16 code units of `text`, without splitting a character.
#[must_use]
pub fn slice_head(text: &str, max_units: usize) -> &str {
    let mut units = 0;
    for (offset, character) in text.char_indices() {
        let next = units + character.len_utf16();
        if next > max_units {
            return &text[..offset];
        }
        units = next;
    }
    text
}

/// The last `max_units` UTF-16 code units of `text`, without splitting a character.
#[must_use]
pub fn slice_tail(text: &str, max_units: usize) -> &str {
    if max_units == 0 {
        return "";
    }
    let mut units = 0;
    for (offset, character) in text.char_indices().rev() {
        units += character.len_utf16();
        if units > max_units {
            return &text[offset + character.len_utf8()..];
        }
    }
    text
}

/// The number of UTF-16 code units in `text`, which is what `String.prototype.length` counts.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The result for content that fits, which is returned unchanged.
fn whole(
    content: &str,
    total_lines: usize,
    total_bytes: usize,
    max_lines: usize,
    max_bytes: usize,
) -> TruncationResult {
    TruncationResult {
        content: content.to_owned(),
        truncated: false,
        truncated_by: None,
        total_lines,
        total_bytes,
        output_lines: total_lines,
        output_bytes: total_bytes,
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// The lines of `content`, without the empty element a trailing newline produces.
fn split_lines_for_counting(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = content.split('\n').collect();
    if content.ends_with('\n') {
        lines.pop();
    }
    lines
}

/// Whether a line is blank once the original's whitespace rules are applied.
///
/// `String.prototype.trim` uses the `WhiteSpace` and `LineTerminator` sets: it removes U+FEFF, which
/// `char::is_whitespace` keeps, and keeps U+0085, which it removes. Both differences are stated here
/// rather than inherited from `str::trim`.
pub(crate) fn is_blank_line(line: &str) -> bool {
    line.trim_matches(is_js_whitespace).is_empty()
}

/// The end of `text` that fits in `max_bytes` UTF-8 bytes, starting at a character boundary.
fn truncate_string_to_bytes_from_end(text: &str, max_bytes: usize) -> String {
    let bytes = text.as_bytes();
    if bytes.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = bytes.len() - max_bytes;
    while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
        start += 1;
    }
    text[start..].to_owned()
}
