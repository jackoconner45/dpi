// Text transforms: wrapping, truncation, slicing, and segment extraction.
//
// Ported from packages/tui/src/utils.ts. Every renderer builds its lines through these, and the
// differential renderer compares those lines byte for byte against the previous frame, so the
// functions reproduce the original's output exactly: where a styled word ends, which resets a line
// carries, and where a wide character is cut.
//
// Two omissions from the original, both deliberate:
//
//   * `flattenLines` is not ported. It exists only to force V8 to flatten the rope string left by
//     concatenation, because such a tree retains several times its own size while cached. A Rust
//     `String` is a contiguous buffer, so the memory it guards against cannot occur and there is
//     nothing to do.
//   * `cjkBreakRegex`, `cjkPunctuationRegex`, `autocompleteSeparatorRegex` and
//     `autocompleteBoundaryRegex` are used by autocomplete and the editor, not by the transforms
//     here (wrap only needs the CJK script membership test, [`is_cjk_cluster`]). They belong to the
//     autocomplete module.
//
// UTF-16 indexing: the original counts `str.length` in code units and slices by them. Every one of
// those spots in the ported functions is guarded by the printable-ASCII fast path, where a code
// unit, a code point and a byte are the same thing, so the port uses byte offsets and character
// offsets interchangeably only where that holds, and cell widths everywhere else.

use crate::ansi::{
    AnsiCodeTracker, ansi_code_len, extract_ansi_code, extract_ansi_codes, get_active_osc8_close,
};
use crate::unicode::tables;
use crate::width::{grapheme_width, graphemes, is_printable_ascii};

/// Re-exported because the transform layer is where callers slice and measure together; the
/// original's `utils.ts` exports `visibleWidth` from the same module as the transforms.
pub use crate::width::visible_width;

/// Result of [`slice_with_width`]: the extracted text and the cells it actually occupies.
///
/// The width can be smaller than the requested length when the request starts or ends inside a wide
/// character, which is what callers use to decide whether a gap needs padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceWithWidth {
    pub text: String,
    pub width: usize,
}

/// Result of [`extract_segments`]: the text before and after an overlay region, with widths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segments {
    pub before: String,
    pub before_width: usize,
    pub after: String,
    pub after_width: usize,
}

/// Whether a character is whitespace according to the original's `/\s/`.
///
/// This is ECMAScript's set, which is not `char::is_whitespace`: it includes the byte order mark
/// (U+FEFF) and excludes NEL (U+0085). The set matters because both token classification and
/// trailing-whitespace trimming use it, and a difference changes where a wrapped line ends.
fn is_js_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'..='\u{000d}'
            | ' '
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// Trailing whitespace trimmed exactly as `String.prototype.trimEnd` does.
fn trim_end_js(text: &str) -> &str {
    let mut end = text.len();
    while end > 0 {
        let Some(ch) = text[..end].chars().next_back() else {
            break;
        };
        if !is_js_whitespace(ch) {
            break;
        }
        end -= ch.len_utf8();
    }
    &text[..end]
}

/// Whether a character is whitespace, matching the original's `isWhitespaceChar`.
pub fn is_whitespace_char(ch: char) -> bool {
    is_js_whitespace(ch)
}

/// The literal characters of `PUNCTUATION_REGEX`, `[(){}[\]<>.,;:'"!?+\-=*/\\|&%^$#@~`]`.
///
/// The original exposes the regex object; a membership test over this string is the same predicate
/// and is what [`is_punctuation_char`] and word navigation use.
pub const PUNCTUATION_CHARS: &str = "(){}[]<>.,;:'\"!?+-=*/\\|&%^$#@~`";

/// Whether a character is punctuation, matching `isPunctuationChar`.
pub fn is_punctuation_char(ch: char) -> bool {
    PUNCTUATION_CHARS.contains(ch)
}

/// Whether a grapheme cluster belongs to a CJK script, the test `cjkBreakRegex` performs.
///
/// Wrap breaks a token at every such cluster so a CJK run is measured and wrapped per character
/// while Latin words stay whole. The editor reuses the same predicate: word wrap, word movement and
/// the autocomplete separator all treat CJK text per character.
pub fn is_cjk_cluster(segment: &str) -> bool {
    segment.chars().any(|ch| {
        let cp = u32::from(ch);
        tables::CJK_SCRIPT
            .binary_search_by(|&(start, end)| {
                if cp < start {
                    std::cmp::Ordering::Greater
                } else if cp > end {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok()
    })
}

/// Split text on CRLF, CR, or LF, as `text.split(/\r\n|\r|\n/)` does.
fn split_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                lines.push(&text[start..i]);
                i += if bytes.get(i + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                start = i;
            }
            b'\n' => {
                lines.push(&text[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    lines.push(&text[start..]);
    lines
}

/// Byte index of the next escape sequence starting at or after `from`, else `text.len()`.
///
/// Mirrors `indexOf("\x1b", from)` followed by skipping lone ESCs. It searches bytes rather than
/// code points so `from` need not be a char boundary: 0x1b never occurs inside a UTF-8 sequence,
/// and the original starts its search at `i + 1`, one code unit into the character at `i`.
fn next_escape(text: &str, from: usize) -> usize {
    let bytes = text.as_bytes();
    let mut index = from;
    while index < bytes.len() {
        if bytes[index] == 0x1b && ansi_code_len(bytes, index) > 0 {
            return index;
        }
        index += 1;
    }
    text.len()
}

/// Wrap text to `width` visible cells, preserving active ANSI styling across the breaks.
///
/// Newlines in the input start a new logical line, and the styling active at the end of one logical
/// line is re-emitted at the start of the next so a style can span them. Each returned line is at
/// most `width` cells wide, has no trailing whitespace, and carries the resets needed to stop
/// underline, strikethrough or a hyperlink leaking into the padding the caller adds.
pub fn wrap_text_with_ansi(text: &str, width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }

    let mut result: Vec<String> = Vec::new();
    let mut tracker = AnsiCodeTracker::new();

    for input_line in split_lines(text) {
        // Styling carries over a literal newline, so the prefix is the state left by earlier lines.
        let prefix = if result.is_empty() {
            String::new()
        } else {
            tracker.active_codes()
        };
        result.extend(wrap_single_line(&(prefix + input_line), width));
        crate::ansi::update_tracker_from_text(input_line, &mut tracker);
    }

    if result.is_empty() {
        vec![String::new()]
    } else {
        result
    }
}

/// Wrap one logical line, assuming a styling prefix has already been prepended.
fn wrap_single_line(line: &str, width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    if visible_width(line) <= width {
        return vec![line.to_string()];
    }

    let mut wrapped: Vec<String> = Vec::new();
    let mut tracker = AnsiCodeTracker::new();
    let tokens = split_into_tokens_with_ansi(line);

    let mut current_line = String::new();
    let mut current_visible_length = 0usize;

    for token in &tokens {
        let token_visible_length = visible_width(token);
        let is_whitespace = is_whitespace_token(token);

        // A token wider than the line cannot be placed, so it is broken per grapheme cluster.
        if token_visible_length > width && !is_whitespace {
            if !current_line.is_empty() {
                // Trim before adding the reset, which would otherwise block the final trim.
                let mut line_to_wrap = trim_end_js(&current_line).to_string();
                let line_end_reset = tracker.line_end_reset();
                if !line_end_reset.is_empty() {
                    line_to_wrap.push_str(&line_end_reset);
                }
                wrapped.push(line_to_wrap);
                current_line.clear();
            }

            let broken = break_long_word(token, width, &mut tracker);
            let last = broken.len() - 1;
            wrapped.extend(broken[..last].iter().cloned());
            current_line = broken[last].clone();
            current_visible_length = visible_width(&current_line);
            continue;
        }

        let total_needed = current_visible_length + token_visible_length;

        if total_needed > width && current_visible_length > 0 {
            let mut line_to_wrap = trim_end_js(&current_line).to_string();
            if is_whitespace {
                // The dropped space may carry codes (e.g. closing a styled word). Keep them on the
                // wrapped line so the style ends there instead of being reopened on the next line.
                line_to_wrap.push_str(&extract_ansi_codes(token));
                crate::ansi::update_tracker_from_text(token, &mut tracker);
            }
            let line_end_reset = tracker.line_end_reset();
            if !line_end_reset.is_empty() {
                line_to_wrap.push_str(&line_end_reset);
            }
            wrapped.push(line_to_wrap);
            if is_whitespace {
                // A new line never starts with whitespace.
                current_line = tracker.active_codes();
                current_visible_length = 0;
                continue;
            }
            current_line = tracker.active_codes() + token;
            current_visible_length = token_visible_length;
        } else if is_whitespace && total_needed > width && token.contains('\x1b') {
            // Whitespace wider than an empty line. Plain spaces are removed by the final trim, but
            // codes after them (e.g. a trailing reset) would block it and leave the line too wide.
            current_line.push_str(&extract_ansi_codes(token));
        } else {
            current_line.push_str(token);
            current_visible_length += token_visible_length;
        }

        crate::ansi::update_tracker_from_text(token, &mut tracker);
    }

    if !current_line.is_empty() {
        // No reset at the end of the final line: the caller decides how the line is terminated.
        wrapped.push(current_line);
    }

    if wrapped.is_empty() {
        vec![String::new()]
    } else {
        wrapped
            .iter()
            .map(|line| trim_end_js(line).to_string())
            .collect()
    }
}

/// Split text into alternating word and space tokens with ANSI codes attached to visible content.
///
/// Codes are held back until the next visible character so a token's styling travels with it, and a
/// CJK cluster becomes a token of its own so CJK wraps per character.
fn split_into_tokens_with_ansi(text: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut pending_ansi = String::new();
    let mut current_kind: Option<bool> = None; // Some(true) is a space token, false a word token.
    let mut i = 0usize;

    while i < text.len() {
        if let Some(ansi) = extract_ansi_code(text, i) {
            pending_ansi.push_str(ansi.code);
            i += ansi.len;
            continue;
        }

        // The visible run up to the next escape sequence, skipping lone ESCs which are visible text.
        let end = next_escape(text, i + 1);

        let chunk = &text[i..end];
        let ascii = is_printable_ascii(chunk);
        let segments: Vec<&str> = if ascii {
            chunk
                .char_indices()
                .map(|(offset, ch)| &chunk[offset..offset + ch.len_utf8()])
                .collect()
        } else {
            graphemes(chunk)
        };

        for segment in segments {
            let segment_is_space = segment == " ";
            if !ascii && !segment_is_space && is_cjk_cluster(segment) {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                    current_kind = None;
                }
                let mut token = std::mem::take(&mut pending_ansi);
                token.push_str(segment);
                tokens.push(token);
                continue;
            }

            let segment_kind = segment_is_space;
            if !current.is_empty() && current_kind != Some(segment_kind) {
                // Flushing the token also ends its kind; the assignment below sets the new one.
                tokens.push(std::mem::take(&mut current));
            }

            if !pending_ansi.is_empty() {
                current.push_str(&pending_ansi);
                pending_ansi.clear();
            }

            current_kind = Some(segment_kind);
            current.push_str(segment);
        }

        i = end;
    }

    // Codes left over have no visible character to attach to: they belong to the last token.
    if !pending_ansi.is_empty() {
        if !current.is_empty() {
            current.push_str(&pending_ansi);
        } else if let Some(last) = tokens.last_mut() {
            last.push_str(&pending_ansi);
        } else {
            current = pending_ansi;
        }
    }

    if !current.is_empty() {
        tokens.push(current);
    }

    tokens
}

/// Whether a token's visible text is only whitespace, ignoring the ANSI codes attached to it.
///
/// Codes closing a styled word attach to the following space, e.g. `"\x1b[22m "`, so they are
/// skipped rather than treated as visible text.
fn is_whitespace_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    let mut i = 0usize;
    while i < token.len() {
        let ch = token[i..]
            .chars()
            .next()
            .expect("index is at a char boundary");
        if ch == '\x1b' {
            let len = ansi_code_len(bytes, i);
            if len == 0 {
                return false; // A lone ESC is visible text.
            }
            i += len;
        } else if ch == ' ' || ('\t'..='\r').contains(&ch) {
            i += 1;
        } else if ch.is_ascii() || !is_js_whitespace(ch) {
            return false;
        } else {
            i += ch.len_utf8();
        }
    }
    true
}

/// Break a token wider than the line into lines at grapheme boundaries.
///
/// Styling is tracked through the token, so each broken line ends with the resets it needs and the
/// next one starts by reopening the active style.
fn break_long_word(word: &str, width: usize, tracker: &mut AnsiCodeTracker) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current_line = tracker.active_codes();
    let mut current_width = 0usize;

    enum Piece<'a> {
        Ansi(&'a str),
        Grapheme(&'a str),
    }

    let mut segments: Vec<Piece<'_>> = Vec::new();
    let mut i = 0usize;
    while i < word.len() {
        if let Some(ansi) = extract_ansi_code(word, i) {
            segments.push(Piece::Ansi(ansi.code));
            i += ansi.len;
            continue;
        }
        let mut end = i;
        while end < word.len() && extract_ansi_code(word, end).is_none() {
            end += word[end..].chars().next().map_or(1, char::len_utf8);
        }
        segments.extend(graphemes(&word[i..end]).into_iter().map(Piece::Grapheme));
        i = end;
    }

    for segment in segments {
        match segment {
            Piece::Ansi(value) => {
                current_line.push_str(value);
                tracker.process(value);
            }
            Piece::Grapheme(value) => {
                // The original measures a broken grapheme with `visibleWidth`, not `graphemeWidth`,
                // and the two differ for a tab inside a grapheme run.
                let width_of = visible_width(value);
                if current_width + width_of > width {
                    let line_end_reset = tracker.line_end_reset();
                    if !line_end_reset.is_empty() {
                        current_line.push_str(&line_end_reset);
                    }
                    lines.push(current_line);
                    current_line = tracker.active_codes();
                    current_width = 0;
                }
                current_line.push_str(value);
                current_width += width_of;
            }
        }
    }

    if !current_line.is_empty() {
        // No reset at the end of the final segment: the caller handles the continuation.
        lines.push(current_line);
    }

    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

/// Truncate a fragment to `max_width` cells without adding an ellipsis.
///
/// ANSI codes of a dropped character are dropped with it, except that codes pending when the cut
/// happens stay with the kept prefix so the prefix is terminated correctly.
fn truncate_fragment_to_width(text: &str, max_width: usize) -> SliceWithWidth {
    if max_width == 0 || text.is_empty() {
        return SliceWithWidth {
            text: String::new(),
            width: 0,
        };
    }

    if is_printable_ascii(text) {
        // Every byte is one cell, so a byte cut is a cell cut.
        let clipped = &text[..max_width.min(text.len())];
        return SliceWithWidth {
            text: clipped.to_string(),
            width: clipped.len(),
        };
    }

    let has_ansi = text.contains('\x1b');
    let has_tabs = text.contains('\t');
    if !has_ansi && !has_tabs {
        let mut result = String::new();
        let mut width = 0usize;
        for segment in graphemes(text) {
            let w = grapheme_width(segment);
            if width + w > max_width {
                break;
            }
            result.push_str(segment);
            width += w;
        }
        return SliceWithWidth {
            text: result,
            width,
        };
    }

    let bytes = text.as_bytes();
    let mut result = String::new();
    let mut width = 0usize;
    let mut i = 0usize;
    let mut pending_ansi = String::new();

    while i < text.len() {
        if let Some(ansi) = extract_ansi_code(text, i) {
            pending_ansi.push_str(ansi.code);
            i += ansi.len;
            continue;
        }

        if bytes[i] == b'\t' {
            if width + 3 > max_width {
                break;
            }
            if !pending_ansi.is_empty() {
                result.push_str(&pending_ansi);
                pending_ansi.clear();
            }
            result.push('\t');
            width += 3;
            i += 1;
            continue;
        }

        let mut end = i;
        while end < text.len() && bytes[end] != b'\t' && ansi_code_len(bytes, end) == 0 {
            end += text[end..].chars().next().map_or(1, char::len_utf8);
        }

        for segment in graphemes(&text[i..end]) {
            let w = grapheme_width(segment);
            if width + w > max_width {
                return SliceWithWidth {
                    text: result,
                    width,
                };
            }
            if !pending_ansi.is_empty() {
                result.push_str(&pending_ansi);
                pending_ansi.clear();
            }
            result.push_str(segment);
            width += w;
        }
        i = end;
    }

    SliceWithWidth {
        text: result,
        width,
    }
}

/// Terminate a truncated prefix: close an open hyperlink, reset styling, then add the ellipsis.
///
/// The reset before the ellipsis is what keeps the ellipsis unstyled, and closing the hyperlink
/// first is what keeps it unclickable.
fn finalize_truncated_result(
    prefix: &str,
    prefix_width: usize,
    ellipsis: &str,
    ellipsis_width: usize,
    max_width: usize,
    pad: bool,
) -> String {
    const RESET: &str = "\x1b[0m";
    let hyperlink_close = get_active_osc8_close(prefix);
    let visible = prefix_width + ellipsis_width;

    let mut result = String::from(prefix);
    result.push_str(&hyperlink_close);
    result.push_str(RESET);
    if !ellipsis.is_empty() {
        result.push_str(ellipsis);
        result.push_str(RESET);
    }

    if pad {
        result.push_str(&" ".repeat(max_width.saturating_sub(visible)));
    }
    result
}

/// Truncate text to `max_width` visible cells, appending `ellipsis` when something was dropped.
///
/// ANSI codes do not count toward the width. With `pad`, the result is padded with spaces to
/// exactly `max_width` cells, which is what let a background cover the whole line.
pub fn truncate_to_width(text: &str, max_width: usize, ellipsis: &str, pad: bool) -> String {
    if max_width == 0 {
        return String::new();
    }

    if text.is_empty() {
        return if pad {
            " ".repeat(max_width)
        } else {
            String::new()
        };
    }

    let ellipsis_width = visible_width(ellipsis);
    if ellipsis_width >= max_width {
        let text_width = visible_width(text);
        if text_width <= max_width {
            return if pad {
                text.to_string() + &" ".repeat(max_width - text_width)
            } else {
                text.to_string()
            };
        }

        let clipped = truncate_fragment_to_width(ellipsis, max_width);
        if clipped.width == 0 {
            return if pad {
                " ".repeat(max_width)
            } else {
                String::new()
            };
        }
        return finalize_truncated_result("", 0, &clipped.text, clipped.width, max_width, pad);
    }

    if is_printable_ascii(text) {
        if text.len() <= max_width {
            return if pad {
                text.to_string() + &" ".repeat(max_width - text.len())
            } else {
                text.to_string()
            };
        }
        // Every byte is a cell here, so the cut is exact.
        let target_width = max_width - ellipsis_width;
        return finalize_truncated_result(
            &text[..target_width],
            target_width,
            ellipsis,
            ellipsis_width,
            max_width,
            pad,
        );
    }

    let target_width = max_width - ellipsis_width;
    let mut result = String::new();
    let mut pending_ansi = String::new();
    let mut visible_so_far = 0usize;
    let mut kept_width = 0usize;
    let mut keep_contiguous_prefix = true;
    let mut overflowed = false;
    let has_ansi = text.contains('\x1b');
    let has_tabs = text.contains('\t');

    let mut index = 0usize;
    if !has_ansi && !has_tabs {
        for segment in graphemes(text) {
            let w = grapheme_width(segment);
            if keep_contiguous_prefix && kept_width + w <= target_width {
                result.push_str(segment);
                kept_width += w;
            } else {
                keep_contiguous_prefix = false;
            }
            visible_so_far += w;
            if visible_so_far > max_width {
                overflowed = true;
                break;
            }
        }
    } else {
        let bytes = text.as_bytes();
        while index < text.len() {
            if let Some(ansi) = extract_ansi_code(text, index) {
                pending_ansi.push_str(ansi.code);
                index += ansi.len;
                continue;
            }

            if bytes[index] == b'\t' {
                if keep_contiguous_prefix && kept_width + 3 <= target_width {
                    if !pending_ansi.is_empty() {
                        result.push_str(&pending_ansi);
                        pending_ansi.clear();
                    }
                    result.push('\t');
                    kept_width += 3;
                } else {
                    keep_contiguous_prefix = false;
                    pending_ansi.clear();
                }
                visible_so_far += 3;
                if visible_so_far > max_width {
                    overflowed = true;
                    break;
                }
                index += 1;
                continue;
            }

            let mut end = index;
            while end < text.len() && bytes[end] != b'\t' && ansi_code_len(bytes, end) == 0 {
                end += text[end..].chars().next().map_or(1, char::len_utf8);
            }

            for segment in graphemes(&text[index..end]) {
                let w = grapheme_width(segment);
                if keep_contiguous_prefix && kept_width + w <= target_width {
                    if !pending_ansi.is_empty() {
                        result.push_str(&pending_ansi);
                        pending_ansi.clear();
                    }
                    result.push_str(segment);
                    kept_width += w;
                } else {
                    keep_contiguous_prefix = false;
                    pending_ansi.clear();
                }

                visible_so_far += w;
                if visible_so_far > max_width {
                    overflowed = true;
                    break;
                }
            }
            if overflowed {
                break;
            }
            index = end;
        }
    }

    let exhausted_input = if has_ansi || has_tabs {
        index >= text.len()
    } else {
        !overflowed
    };
    if !overflowed && exhausted_input {
        return if pad {
            text.to_string() + &" ".repeat(max_width.saturating_sub(visible_so_far))
        } else {
            text.to_string()
        };
    }

    finalize_truncated_result(
        &result,
        kept_width,
        ellipsis,
        ellipsis_width,
        max_width,
        pad,
    )
}

/// Extract a range of visible columns from a line, handling ANSI codes and wide characters.
///
/// With `strict`, a wide character that would extend past the end of the range is excluded rather
/// than included half-covered.
pub fn slice_by_column(line: &str, start_col: usize, length: usize, strict: bool) -> String {
    slice_with_width(line, start_col, length, strict).text
}

/// Like [`slice_by_column`] but also reports the cells the result actually occupies.
pub fn slice_with_width(
    line: &str,
    start_col: usize,
    length: usize,
    strict: bool,
) -> SliceWithWidth {
    if length == 0 {
        return SliceWithWidth {
            text: String::new(),
            width: 0,
        };
    }
    // Saturating: a caller passing an absurd length must clamp, not panic on overflow.
    let end_col = start_col.saturating_add(length);
    let mut result = String::new();
    let mut result_width = 0usize;
    let mut current_col = 0usize;
    let mut i = 0usize;
    let mut pending_ansi = String::new();

    let bytes = line.as_bytes();
    while i < line.len() {
        if let Some(ansi) = extract_ansi_code(line, i) {
            // APC sequences (cursor markers) are positional one-shot commands, not persistent style
            // state, so codes from before the range carry over only when they are not APC.
            if current_col >= start_col && current_col < end_col {
                // Keep the original order: codes from before the range precede codes at the boundary.
                result.push_str(&pending_ansi);
                result.push_str(ansi.code);
                pending_ansi.clear();
            } else if current_col < start_col && !ansi.code.starts_with("\x1b_") {
                pending_ansi.push_str(ansi.code);
            }
            i += ansi.len;
            continue;
        }

        let mut text_end = i;
        while text_end < line.len() && ansi_code_len(bytes, text_end) == 0 {
            text_end += line[text_end..].chars().next().map_or(1, char::len_utf8);
        }

        let text = &line[i..text_end];
        // Printable ASCII is one cell per character, so the range maps directly onto bytes.
        if is_printable_ascii(text) {
            let from = start_col.saturating_sub(current_col);
            let to = text.len().min(end_col.saturating_sub(current_col));
            if to > from {
                result.push_str(&pending_ansi);
                pending_ansi.clear();
                result.push_str(&text[from..to]);
                result_width += to - from;
            }
            current_col += text.len();
            i = text_end;
            if current_col >= end_col {
                break;
            }
            continue;
        }

        for segment in graphemes(text) {
            let w = grapheme_width(segment);
            let in_range = current_col >= start_col && current_col < end_col;
            let fits = !strict || current_col + w <= end_col;
            if in_range && fits {
                if !pending_ansi.is_empty() {
                    result.push_str(&pending_ansi);
                    pending_ansi.clear();
                }
                result.push_str(segment);
                result_width += w;
            }
            current_col += w;
            if current_col >= end_col {
                break;
            }
        }
        i = text_end;
        if current_col >= end_col {
            break;
        }
    }

    SliceWithWidth {
        text: result,
        width: result_width,
    }
}

/// Extract the text before an overlay region and the text after it, in one pass.
///
/// Compositing needs both sides, and the "after" side has to start with the styling that was active
/// where the overlay begins, so SGR state is tracked through the whole line even though the overlay
/// region itself is dropped.
pub fn extract_segments(
    line: &str,
    before_end: usize,
    after_start: usize,
    after_len: usize,
    strict_after: bool,
) -> Segments {
    let mut before = String::new();
    let mut before_width = 0usize;
    let mut after = String::new();
    let mut after_width = 0usize;
    let mut current_col = 0usize;
    let mut i = 0usize;
    let mut pending_ansi_before = String::new();
    let mut after_started = false;
    // Saturating: a caller passing an absurd length must clamp, not panic on overflow.
    let after_end = after_start.saturating_add(after_len);

    let mut tracker = AnsiCodeTracker::new();
    let bytes = line.as_bytes();

    while i < line.len() {
        if let Some(ansi) = extract_ansi_code(line, i) {
            tracker.process(ansi.code);
            if current_col < before_end {
                pending_ansi_before.push_str(ansi.code);
            } else if current_col >= after_start
                && current_col < after_end
                && (after_started || ansi.code.starts_with("\x1b_"))
            {
                // SGR codes are only included after "after" started, since the styling is already
                // prepended by then. Zero-width APC markers are kept at the boundary too.
                after.push_str(ansi.code);
            }
            i += ansi.len;
            continue;
        }

        let mut text_end = i;
        while text_end < line.len() && ansi_code_len(bytes, text_end) == 0 {
            text_end += line[text_end..].chars().next().map_or(1, char::len_utf8);
        }

        let done = |current_col: usize| {
            if after_len == 0 {
                current_col >= before_end
            } else {
                current_col >= after_end
            }
        };

        for segment in graphemes(&line[i..text_end]) {
            let w = grapheme_width(segment);

            if current_col < before_end && current_col + w <= before_end {
                if !pending_ansi_before.is_empty() {
                    before.push_str(&pending_ansi_before);
                    pending_ansi_before.clear();
                }
                before.push_str(segment);
                before_width += w;
            } else if current_col >= after_start && current_col < after_end {
                let fits = !strict_after || current_col + w <= after_end;
                if fits {
                    // On the first "after" grapheme, prepend the styling inherited from before.
                    if !after_started {
                        after.push_str(&tracker.active_codes());
                        after_started = true;
                    }
                    after.push_str(segment);
                    after_width += w;
                }
            }

            current_col += w;
            if done(current_col) {
                break;
            }
        }
        i = text_end;
        if done(current_col) {
            break;
        }
    }

    Segments {
        before,
        before_width,
        after,
        after_width,
    }
}

/// Paint a line's content and its padding to `width` cells with a background.
///
/// Padding happens before the painter runs so the background covers the whole line rather than just
/// the text.
pub fn apply_background_to_line(line: &str, width: usize, bg: &dyn Fn(&str) -> String) -> String {
    let visible = visible_width(line);
    let padding = " ".repeat(width.saturating_sub(visible));
    bg(&(line.to_string() + &padding))
}

/// Replace each run of C0 and C1 control characters (ESC, BEL, newlines, ...) with one space.
///
/// Runs collapse to a single space because a control sequence occupies no cells, so keeping one
/// space per character would shift the rest of the line.
pub fn replace_control_characters(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for ch in text.chars() {
        let is_control = matches!(ch, '\u{0000}'..='\u{001f}' | '\u{007f}'..='\u{009f}');
        if is_control {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            out.push(ch);
            in_run = false;
        }
    }
    out
}

/// Normalize text for terminal output without changing the logical editor content.
///
/// Some terminals repaint precomposed Thai/Lao AM vowels inconsistently, so they are decomposed to
/// sequences of the same cell width which avoid stale cells. Visible tabs become the three spaces
/// the layout assumes, while tabs inside terminal string sequences are left alone.
pub fn normalize_terminal_output(text: &str) -> String {
    let normalized = if text.contains(['\u{0e33}', '\u{0eb3}']) {
        let mut out = String::with_capacity(text.len());
        for ch in text.chars() {
            match ch {
                '\u{0e33}' => out.push_str("\u{0e4d}\u{0e32}"),
                '\u{0eb3}' => out.push_str("\u{0ecd}\u{0eb2}"),
                _ => out.push(ch),
            }
        }
        out
    } else {
        text.to_string()
    };

    if !normalized.contains('\t') {
        return normalized;
    }

    let mut result = String::with_capacity(normalized.len());
    let mut i = 0usize;
    while i < normalized.len() {
        if let Some(ansi) = extract_ansi_code(&normalized, i) {
            result.push_str(ansi.code);
            i += ansi.len;
            continue;
        }
        let ch = normalized[i..]
            .chars()
            .next()
            .expect("index is at a char boundary");
        if ch == '\t' {
            result.push_str("   ");
        } else {
            result.push(ch);
        }
        i += ch.len_utf8();
    }
    result
}

/// The terminal-cell range occupied by the grapheme at a visible column.
///
/// Returns `None` past the end of the line. Zero-width graphemes never own a column, so a column
/// always maps to the wide or single-cell grapheme covering it.
pub fn get_grapheme_cell_range(line: &str, column: usize) -> Option<(usize, usize)> {
    grapheme_bounds_at(line, column).map(|bounds| (bounds.start_col, bounds.end_col))
}

/// Where the grapheme covering a visible column sits: its columns and its byte range.
///
/// A caller that rewrites the line around that grapheme needs the byte range, because a column is
/// not a byte offset once the line carries escape sequences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphemeBounds {
    pub start_col: usize,
    pub end_col: usize,
    pub start_byte: usize,
    pub end_byte: usize,
}

/// Byte and cell range of the grapheme covering a column, or `None` past the end of the line.
pub fn grapheme_bounds_at(line: &str, column: usize) -> Option<GraphemeBounds> {
    let bytes = line.as_bytes();
    let mut current_col = 0usize;
    let mut i = 0usize;
    while i < line.len() {
        if let Some(ansi) = extract_ansi_code(line, i) {
            i += ansi.len;
            continue;
        }

        let mut text_end = i;
        while text_end < line.len() && ansi_code_len(bytes, text_end) == 0 {
            text_end += line[text_end..].chars().next().map_or(1, char::len_utf8);
        }
        let text = &line[i..text_end];

        // Printable ASCII is one cell per character.
        if is_printable_ascii(text) {
            if column >= current_col && column < current_col + text.len() {
                let start_byte = i + (column - current_col);
                return Some(GraphemeBounds {
                    start_col: column,
                    end_col: column + 1,
                    start_byte,
                    end_byte: start_byte + 1,
                });
            }
            current_col += text.len();
            i = text_end;
            continue;
        }

        let mut segment_start = i;
        for segment in graphemes(text) {
            let width = grapheme_width(segment);
            if width > 0 && column >= current_col && column < current_col + width {
                return Some(GraphemeBounds {
                    start_col: current_col,
                    end_col: current_col + width,
                    start_byte: segment_start,
                    end_byte: segment_start + segment.len(),
                });
            }
            current_col += width;
            segment_start += segment.len();
        }
        i = text_end;
    }
    None
}

/// The run of escape sequences that ends exactly at `end`, as `(start_byte, codes)`.
///
/// A cell's styling lives in the codes written immediately before it, so a caller replacing that
/// cell treats the run as part of the cell: replaying it into the replacement keeps the background
/// the row already had.
pub fn ansi_code_run_before(line: &str, end: usize) -> (usize, &str) {
    let mut start = end;
    while let Some(offset) = line[..start].rfind('\x1b') {
        match extract_ansi_code(line, offset) {
            Some(ansi) if offset + ansi.len == start => start = offset,
            _ => break,
        }
    }
    (start, &line[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: &str = "\x1b[31m";
    const RESET: &str = "\x1b[0m";

    #[test]
    fn empty_input_wraps_to_one_empty_line() {
        assert_eq!(wrap_text_with_ansi("", 10), vec![String::new()]);
    }

    #[test]
    fn text_that_fits_is_returned_as_one_line() {
        assert_eq!(wrap_text_with_ansi("abc", 3), vec!["abc".to_string()]);
    }

    #[test]
    fn trailing_whitespace_is_trimmed_from_wrapped_lines() {
        let lines = wrap_text_with_ansi("hello world", 6);
        assert_eq!(lines, vec!["hello".to_string(), "world".to_string()]);
    }

    #[test]
    fn styling_is_reopened_after_a_wrap() {
        let lines = wrap_text_with_ansi(&format!("{RED}red red{RESET}"), 4);
        assert_eq!(lines[0], format!("{RED}red"));
        assert_eq!(lines[1], format!("{RED}red{RESET}"));
    }

    #[test]
    fn truncation_resets_before_the_ellipsis() {
        assert_eq!(
            truncate_to_width(&format!("{RED}abcdef{RESET}"), 4, "...", false),
            format!("{RED}a{RESET}...{RESET}")
        );
    }

    #[test]
    fn truncation_pads_to_exactly_the_requested_width() {
        assert_eq!(truncate_to_width("ab", 5, "...", true), "ab   ");
    }

    #[test]
    fn wide_character_straddling_a_cut_is_excluded_when_strict() {
        // "日" is two cells, so a range of one cell cannot cover it.
        assert_eq!(slice_by_column("日本", 0, 1, true), "");
        assert_eq!(slice_by_column("日本", 0, 1, false), "日");
        assert_eq!(slice_by_column("日本", 0, 2, true), "日");
    }

    #[test]
    fn slicing_keeps_the_styling_of_the_range() {
        assert_eq!(
            slice_by_column(&format!("{RED}ab{RESET}cd"), 0, 2, true),
            format!("{RED}ab")
        );
    }

    #[test]
    fn segments_split_a_line_at_the_overlay_bounds() {
        let segments = extract_segments("abcdef", 2, 4, 2, true);
        assert_eq!(segments.before, "ab");
        assert_eq!(segments.before_width, 2);
        assert_eq!(segments.after, "ef");
        assert_eq!(segments.after_width, 2);
    }

    #[test]
    fn control_character_runs_collapse_to_one_space() {
        assert_eq!(replace_control_characters("a\x00\x01\x02b"), "a b");
        assert_eq!(replace_control_characters("\x1b[31m"), " [31m");
    }

    #[test]
    fn thai_am_vowels_are_decomposed() {
        assert_eq!(normalize_terminal_output("\u{0e33}"), "\u{0e4d}\u{0e32}");
    }

    #[test]
    fn tabs_inside_escape_sequences_are_untouched() {
        assert_eq!(
            normalize_terminal_output("\x1b]0;a\tb\x07x\ty"),
            "\x1b]0;a\tb\x07x   y"
        );
    }

    #[test]
    fn grapheme_ranges_cover_wide_characters() {
        assert_eq!(get_grapheme_cell_range("a日", 0), Some((0, 1)));
        assert_eq!(get_grapheme_cell_range("a日", 1), Some((1, 3)));
        assert_eq!(get_grapheme_cell_range("a日", 3), None);
    }

    #[test]
    fn punctuation_is_the_ascii_set() {
        assert!(is_punctuation_char('.'));
        assert!(is_punctuation_char('|'));
        assert!(!is_punctuation_char('a'));
        assert!(!is_punctuation_char('、'));
    }
}
