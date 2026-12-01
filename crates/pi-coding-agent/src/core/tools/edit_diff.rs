// Diffing and applying one edit: the alignment, the two diff renderings, and the fuzzy matcher.
//
// `core/tools/edit-diff.ts` (745 lines). The edit tool is mostly this module: it turns a
// `{oldText, newText}` pair into a replacement of the file's bytes, and reports what changed in two
// forms - a display diff with line numbers, and a unified patch.
//
// Two things in it are not obvious, and both are the reason this is a faithful port rather than a
// convenient one:
//
//   * **The alignment is jsdiff 8.0.4's.** The display diff and the patch are byte-for-byte what the
//     original prints, and both come from jsdiff's line diff, which is a Myers walk with jsdiff's own
//     tie-breaking (prefer the removal when the two candidates reach equally far), its own pruning of
//     diagonals that have hit an edge, and its own grouping of equal runs. A different-but-equally-
//     short alignment reorders the `-`/`+` blocks of a repeated line, which changes the text the model
//     reads back. So the engine below is ported statement for statement, including the merged-token
//     line tokenizer and the component-list builder.
//   * **Indices are UTF-16 code units.** `matchIndex`, `matchLength` and every `indexOf` in the
//     original count `String.prototype.length` units, and the values are part of what a caller sees.
//     One character outside the basic plane therefore counts as two. The helpers at the bottom of this
//     file are that arithmetic; using byte offsets instead would agree on ASCII and disagree, silently,
//     on an emoji or a rare CJK character.
//
// The rest is the edit policy itself: exact match first, then a fuzzy match over NFKC-normalized text
// with trailing whitespace stripped and typographic quotes, dashes and spaces folded to ASCII; all
// edits matched against the *same* base, applied in reverse; and, when fuzzy matching was needed, the
// touched lines widened to whole lines so untouched lines keep their original bytes.

use unicode_normalization::UnicodeNormalization as _;

use crate::path_utils::resolve_to_cwd;
use crate::text::{is_js_whitespace, split_bom};

/// How many unchanged lines a display diff shows on each side of a change.
pub const DEFAULT_CONTEXT_LINES: usize = 4;

/// Unchanged lines kept on each side of a replacement's window in [`generate_edit_diff`].
///
/// Well above the four context lines shown, so jsdiff aligns a change within its window the way it
/// would over the whole file.
const DIFF_WINDOW_MARGIN_LINES: usize = 32;

/// Why an edit could not be applied.
///
/// Every variant is a message the original throws, and the edit tool reports it to the model as the
/// tool failure's text, so the wording is the contract rather than a summary of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditError {
    /// The message, exactly as the original throws it.
    pub message: String,
}

impl EditError {
    /// An error with the given message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for EditError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for EditError {}

/// One targeted replacement, as the tool's `edits[]` carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    /// The text to find. Must occur exactly once in the base content.
    pub old_text: String,
    /// What to put in its place.
    pub new_text: String,
}

/// A replacement of `match_length` units at `match_index`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextReplacement {
    /// Offset of the replaced range, in UTF-16 code units.
    pub match_index: usize,
    /// Length of the replaced range, in UTF-16 code units.
    pub match_length: usize,
    /// The text that takes its place.
    pub new_text: String,
}

/// What [`fuzzy_find_text`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuzzyMatchResult {
    /// Whether a match was found.
    pub found: bool,
    /// Where it starts, in the content named by [`Self::content_for_replacement`].
    pub index: usize,
    /// How long the match is, in that content.
    pub match_length: usize,
    /// Whether the fuzzy form was needed; `false` means an exact match.
    pub used_fuzzy_match: bool,
    /// The content the replacement offsets refer to: the original for an exact match, the
    /// fuzzy-normalized form otherwise.
    pub content_for_replacement: String,
}

/// What applying a file's edits produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedEditsResult {
    /// The content the replacements were matched against, always the LF-normalized input.
    pub base_content: String,
    /// The content after the replacements.
    pub new_content: String,
    /// The replacements, sorted by offset. They turn `base_content` into `new_content`.
    pub replacements: Vec<TextReplacement>,
}

/// A display diff and a unified patch for one edit, as the edit tool returns them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditDiff {
    /// The display-oriented diff.
    pub diff: String,
    /// The unified patch.
    pub patch: String,
    /// The new file's line number of the first change, for editor navigation.
    pub first_changed_line: Option<usize>,
}

/// The outcome of a preview, `EditDiffResult | EditDiffError`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrecomputedDiff {
    /// The diff, without applying anything.
    Diff {
        /// The display diff.
        diff: String,
        /// The new file's first changed line.
        first_changed_line: Option<usize>,
    },
    /// Why no diff could be produced.
    Error {
        /// The message, as the tool would report it.
        error: String,
    },
}

/// `\r\n` and lone `\r` to `\n`.
#[must_use]
pub fn normalize_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Folds the typography a model's `oldText` gets wrong, and strips trailing whitespace per line.
///
/// `String.prototype.normalize("NFKC")` first - fullwidth forms, ligatures and circled letters become
/// their plain equivalents - then trailing whitespace per line, then the typographic quotes, dashes and
/// spaces that a document carries but a model retypes as ASCII.
#[must_use]
pub fn normalize_for_fuzzy_match(text: &str) -> String {
    let normalized: String = text.nfkc().collect();
    let trimmed: String = normalized
        .split('\n')
        .map(|line| line.trim_end_matches(is_js_whitespace))
        .collect::<Vec<_>>()
        .join("\n");
    trimmed
        .chars()
        .map(|character| match character {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

/// Applies replacements matched in `normalize_to_lf(original)` to `original` itself.
///
/// Text outside the replaced ranges keeps its bytes, including its line endings. A line break in the
/// new text takes the ending of the line where the range starts, and the result, normalized to LF,
/// equals the replacements applied to the normalized content.
#[must_use]
pub fn apply_replacements_to_original(
    original_content: &str,
    replacements: &[TextReplacement],
) -> String {
    // Only CRLF changes length when normalizing: the LF of the n-th CRLF (at original offset p) is at
    // p - n in the normalized text. Adding the number of CRLFs before a normalized offset gives the
    // original offset, and a range that covers that LF covers the whole CRLF.
    let mut mapper = OriginalOffset {
        text: original_content,
        crlf_before: 0,
        next_crlf: index_of(original_content, "\r\n"),
    };

    // Built as one string: a part can be a borrowed slice of the original or a replacement's
    // rewritten text, and the CR/LF seam rule has to look at the previous part's last character.
    let mut out = String::with_capacity(original_content.len());
    let mut ends_with_cr = false;
    let push = |out: &mut String, part: &str, ends_with_cr: &mut bool| {
        if part.is_empty() {
            return;
        }
        if *ends_with_cr && part.starts_with('\n') {
            out.push('\n');
        }
        out.push_str(part);
        *ends_with_cr = part.ends_with('\r');
    };
    let mut position = 0;
    for replacement in replacements {
        let start = mapper.original_offset(replacement.match_index);
        push(
            &mut out,
            slice_units(original_content, position, start),
            &mut ends_with_cr,
        );
        let ending = line_ending_at(original_content, start);
        // A CR before a seam and an LF after it would merge into one CRLF break, for example a kept
        // lone CR followed by inserted text that starts with LF, or both sides of a deleted range.
        // Adding an LF turns the CR into a CRLF of its own, so the written file has the breaks the
        // diff shows. That is why the new text is rewritten to the local ending first.
        if ending == "\n" {
            push(&mut out, &replacement.new_text, &mut ends_with_cr);
        } else {
            let with_ending = replacement.new_text.replace('\n', ending);
            push(&mut out, &with_ending, &mut ends_with_cr);
        }
        position = mapper.original_offset(replacement.match_index + replacement.match_length);
    }
    push(
        &mut out,
        slice_from(original_content, position),
        &mut ends_with_cr,
    );
    out
}

/// The CRLF-aware mapping from normalized offsets to original ones.
struct OriginalOffset<'a> {
    text: &'a str,
    crlf_before: usize,
    next_crlf: Option<usize>,
}

impl OriginalOffset<'_> {
    /// The original offset of a normalized one, consuming the CRLFs it passes.
    fn original_offset(&mut self, offset: usize) -> usize {
        while let Some(next) = self.next_crlf {
            if next - self.crlf_before >= offset {
                break;
            }
            self.crlf_before += 1;
            self.next_crlf = index_of_from(self.text, "\r\n", next + 2);
        }
        offset + self.crlf_before
    }
}

/// The line ending of the line containing `offset`.
///
/// Its own LF or CRLF, or that of the line before for an unterminated last line. A lone CR only counts
/// in a file with no LF anywhere: elsewhere it is more likely a control character inside a line.
fn line_ending_at(content: &str, offset: usize) -> &'static str {
    let line_feed = match index_of_from(content, "\n", offset) {
        Some(index) => Some(index),
        None => last_index_of_at_or_before(content, "\n", offset),
    };
    let Some(line_feed) = line_feed else {
        return if content.contains('\r') { "\r" } else { "\n" };
    };
    if line_feed > 0 && char_before(content, line_feed) == Some('\r') {
        "\r\n"
    } else {
        "\n"
    }
}

/// Why an edit was rejected, in the wording the original throws.
fn empty_old_text_error(path: &str, edit_index: usize, total_edits: usize) -> EditError {
    if total_edits == 1 {
        EditError::new(format!("oldText must not be empty in {path}."))
    } else {
        EditError::new(format!(
            "edits[{edit_index}].oldText must not be empty in {path}."
        ))
    }
}

/// The error for an `oldText` that is not in the file.
fn not_found_error(path: &str, edit_index: usize, total_edits: usize) -> EditError {
    if total_edits == 1 {
        EditError::new(format!(
            "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
        ))
    } else {
        EditError::new(format!(
            "Could not find edits[{edit_index}] in {path}. The oldText must match exactly including all whitespace and newlines."
        ))
    }
}

/// The error for an `oldText` that occurs more than once.
fn duplicate_error(
    path: &str,
    edit_index: usize,
    total_edits: usize,
    occurrences: usize,
) -> EditError {
    if total_edits == 1 {
        EditError::new(format!(
            "Found {occurrences} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique."
        ))
    } else {
        EditError::new(format!(
            "Found {occurrences} occurrences of edits[{edit_index}] in {path}. Each oldText must be unique. Please provide more context to make it unique."
        ))
    }
}

/// The error for replacements that leave the content unchanged.
fn no_change_error(path: &str, total_edits: usize) -> EditError {
    if total_edits == 1 {
        EditError::new(format!(
            "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
        ))
    } else {
        EditError::new(format!(
            "No changes made to {path}. The replacements produced identical content."
        ))
    }
}

/// Finds `old_text` in `content`, exactly first and then fuzzily.
#[must_use]
pub fn fuzzy_find_text(content: &str, old_text: &str) -> FuzzyMatchResult {
    if let Some(index) = index_of(content, old_text) {
        return FuzzyMatchResult {
            found: true,
            index,
            match_length: units(old_text),
            used_fuzzy_match: false,
            content_for_replacement: content.to_owned(),
        };
    }

    // Work entirely in normalized space: the offsets are the normalized content's, and the caller
    // decides how much of the normalized output to write back.
    let fuzzy_content = normalize_for_fuzzy_match(content);
    let fuzzy_old_text = normalize_for_fuzzy_match(old_text);
    match index_of(&fuzzy_content, &fuzzy_old_text) {
        None => FuzzyMatchResult {
            found: false,
            index: 0,
            match_length: 0,
            used_fuzzy_match: false,
            content_for_replacement: content.to_owned(),
        },
        Some(index) => FuzzyMatchResult {
            found: true,
            index,
            match_length: units(&fuzzy_old_text),
            used_fuzzy_match: true,
            content_for_replacement: fuzzy_content,
        },
    }
}

/// How often `old_text` occurs in `content`, counting through the fuzzy normalization.
///
/// `fuzzyContent.split(fuzzyOldText).length - 1` in the original; splitting on a non-empty needle counts
/// the gaps between non-overlapping occurrences, which is what this counts too.
fn count_occurrences(content: &str, old_text: &str) -> usize {
    let fuzzy_content = normalize_for_fuzzy_match(content);
    let fuzzy_old_text = normalize_for_fuzzy_match(old_text);
    if fuzzy_old_text.is_empty() {
        return 0;
    }
    fuzzy_content.matches(&fuzzy_old_text).count()
}

/// Applies one or more exact-text replacements to LF-normalized content.
///
/// All edits are matched against the same base, which is why the offsets stay independent and are then
/// applied in reverse. When any edit needs the fuzzy form, the whole operation runs in fuzzy-normalized
/// space and the touched lines are widened so untouched lines keep their original bytes.
pub fn apply_edits_to_normalized_content(
    normalized_content: &str,
    edits: &[Edit],
    path: &str,
) -> Result<AppliedEditsResult, EditError> {
    let normalized_edits: Vec<Edit> = edits
        .iter()
        .map(|edit| Edit {
            old_text: normalize_to_lf(&edit.old_text),
            new_text: normalize_to_lf(&edit.new_text),
        })
        .collect();

    for (index, edit) in normalized_edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(empty_old_text_error(path, index, normalized_edits.len()));
        }
    }

    let initial_matches: Vec<FuzzyMatchResult> = normalized_edits
        .iter()
        .map(|edit| fuzzy_find_text(normalized_content, &edit.old_text))
        .collect();
    let used_fuzzy_match = initial_matches.iter().any(|found| found.used_fuzzy_match);
    let replacement_base_content = if used_fuzzy_match {
        normalize_for_fuzzy_match(normalized_content)
    } else {
        normalized_content.to_owned()
    };

    let mut matched_edits: Vec<(usize, TextReplacement)> = Vec::new();
    for (index, edit) in normalized_edits.iter().enumerate() {
        let found = fuzzy_find_text(&replacement_base_content, &edit.old_text);
        if !found.found {
            return Err(not_found_error(path, index, normalized_edits.len()));
        }
        let occurrences = count_occurrences(&replacement_base_content, &edit.old_text);
        if occurrences > 1 {
            return Err(duplicate_error(
                path,
                index,
                normalized_edits.len(),
                occurrences,
            ));
        }
        matched_edits.push((
            index,
            TextReplacement {
                match_index: found.index,
                match_length: found.match_length,
                new_text: edit.new_text.clone(),
            },
        ));
    }

    matched_edits.sort_by_key(|(_, replacement)| replacement.match_index);
    for pair in matched_edits.windows(2) {
        let (previous_edit, previous) = &pair[0];
        let (current_edit, current) = &pair[1];
        if previous.match_index + previous.match_length > current.match_index {
            return Err(EditError::new(format!(
                "edits[{previous_edit}] and edits[{current_edit}] overlap in {path}. Merge them into one edit or target disjoint regions."
            )));
        }
    }

    let replacements = if used_fuzzy_match {
        widen_replacements_to_lines(
            normalized_content,
            &replacement_base_content,
            &matched_edits,
        )?
    } else {
        matched_edits
            .into_iter()
            .map(|(_, replacement)| replacement)
            .collect()
    };
    let new_content = apply_replacements(normalized_content, &replacements, 0);

    if normalized_content == new_content {
        return Err(no_change_error(path, normalized_edits.len()));
    }

    Ok(AppliedEditsResult {
        base_content: normalized_content.to_owned(),
        new_content,
        replacements,
    })
}

/// A run of lines one group of replacements touches.
struct LineGroup {
    start_line: usize,
    end_line: usize,
    replacements: Vec<TextReplacement>,
}

/// Turns replacements of a normalized base into replacements of the original, keeping untouched lines.
///
/// Each replacement is widened to the lines it touches, and those lines are rewritten from the
/// normalized base; every other line keeps its original text. The actual ranges drive the preservation,
/// so duplicate normalized lines cannot be aligned to the wrong occurrence.
fn widen_replacements_to_lines(
    original_content: &str,
    base_content: &str,
    replacements: &[(usize, TextReplacement)],
) -> Result<Vec<TextReplacement>, EditError> {
    let original_lines = line_spans(original_content);
    let base_lines = line_spans(base_content);
    if original_lines.len() != base_lines.len() {
        return Err(EditError::new(
            "Cannot preserve unchanged lines because the base content has a different line count.",
        ));
    }

    let mut groups: Vec<LineGroup> = Vec::new();
    let mut sorted: Vec<&(usize, TextReplacement)> = replacements.iter().collect();
    sorted.sort_by_key(|(_, replacement)| replacement.match_index);
    for (_, replacement) in sorted {
        let (start_line, end_line) = replacement_line_range(&base_lines, replacement)?;
        match groups.last_mut() {
            Some(current) if start_line < current.end_line => {
                current.end_line = current.end_line.max(end_line);
                current.replacements.push(replacement.clone());
            }
            _ => groups.push(LineGroup {
                start_line,
                end_line,
                replacements: vec![replacement.clone()],
            }),
        }
    }

    Ok(groups
        .into_iter()
        .map(|group| {
            let group_start = base_lines[group.start_line].start;
            let group_end = base_lines[group.end_line - 1].end;
            let original_start = original_lines[group.start_line].start;
            let inside = slice_units(base_content, group_start, group_end);
            TextReplacement {
                match_index: original_start,
                match_length: original_lines[group.end_line - 1].end - original_start,
                new_text: apply_replacements(inside, &group.replacements, group_start),
            }
        })
        .collect())
}

/// The 0-based line range a replacement touches, `end_line` exclusive.
fn replacement_line_range(
    lines: &[LineSpan],
    replacement: &TextReplacement,
) -> Result<(usize, usize), EditError> {
    let replacement_start = replacement.match_index;
    let replacement_end = replacement.match_index + replacement.match_length;

    let start_line = lines
        .iter()
        .position(|line| replacement_start >= line.start && replacement_start < line.end);
    let Some(start_line) = start_line else {
        return Err(EditError::new(
            "Replacement range is outside the base content.",
        ));
    };

    let mut end_line = start_line;
    while end_line < lines.len() && lines[end_line].end < replacement_end {
        end_line += 1;
    }
    if end_line >= lines.len() {
        return Err(EditError::new(
            "Replacement range is outside the base content.",
        ));
    }
    Ok((start_line, end_line + 1))
}

/// Applies replacements to `content`, subtracting `offset` from their indices, in reverse order.
fn apply_replacements(content: &str, replacements: &[TextReplacement], offset: usize) -> String {
    let mut result = content.to_owned();
    for replacement in replacements.iter().rev() {
        let start = replacement.match_index - offset;
        let end = start + replacement.match_length;
        result = format!(
            "{}{}{}",
            slice_units(&result, 0, start),
            replacement.new_text,
            slice_from(&result, end)
        );
    }
    result
}

/// One line's byte offsets, as the original's `{start, end}` pair.
struct LineSpan {
    start: usize,
    end: usize,
}

/// The spans of `content`'s lines, by `content.match(/[^\n]*\n|[^\n]+/g)`.
///
/// The spans are in UTF-16 units, like the offsets they are compared against.
fn line_spans(content: &str) -> Vec<LineSpan> {
    let mut spans = Vec::new();
    let mut start = 0;
    let mut unit = 0;
    for line in split_lines_with_endings(content) {
        let length = units(line);
        spans.push(LineSpan {
            start: unit,
            end: unit + length,
        });
        unit += length;
        start += line.len();
    }
    let _ = start;
    spans
}

/// The lines of `content`, each keeping its `\n`, with a final unterminated line as it is.
fn split_lines_with_endings(content: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, _) in content.match_indices('\n') {
        lines.push(&content[start..=index]);
        start = index + 1;
    }
    if start < content.len() {
        lines.push(&content[start..]);
    }
    lines
}

/// The display diff and unified patch for one edit computed without applying it, `computeEditsDiff`.
pub fn compute_edits_diff(path: &str, edits: &[Edit], cwd: &str) -> PrecomputedDiff {
    let absolute_path = resolve_to_cwd(path, cwd);
    match std::fs::metadata(&absolute_path) {
        Ok(_) => {}
        Err(error) => {
            // `access(path, R_OK)` throws for a missing file and for one the process cannot read, and
            // its `code` is what the message carries.
            let detail = match io_error_code(&error) {
                Some(code) => format!("Error code: {code}"),
                None => error.to_string(),
            };
            return PrecomputedDiff::Error {
                error: format!("Could not edit file: {path}. {detail}."),
            };
        }
    }

    let raw_content = match std::fs::read_to_string(&absolute_path) {
        Ok(text) => text,
        Err(error) => {
            return PrecomputedDiff::Error {
                error: io_error_code(&error).unwrap_or("EIO").to_owned(),
            };
        }
    };

    // The BOM is stripped before matching: a model will not put an invisible one in `oldText`.
    let content = split_bom(&raw_content).text;
    let normalized = normalize_to_lf(content);
    match apply_edits_to_normalized_content(&normalized, edits, path) {
        Err(error) => PrecomputedDiff::Error {
            error: error.message,
        },
        Ok(applied) => {
            let generated = generate_edit_diff(
                path,
                &applied.base_content,
                &applied.new_content,
                &applied.replacements,
                DEFAULT_CONTEXT_LINES,
            );
            PrecomputedDiff::Diff {
                diff: generated.diff,
                first_changed_line: generated.first_changed_line,
            }
        }
    }
}

/// The display diff for a single edit computed without applying it, `computeEditDiff`.
#[must_use]
pub fn compute_edit_diff(path: &str, old_text: &str, new_text: &str, cwd: &str) -> PrecomputedDiff {
    compute_edits_diff(
        path,
        &[Edit {
            old_text: old_text.to_owned(),
            new_text: new_text.to_owned(),
        }],
        cwd,
    )
}

/// The `code` of an `std::io::Error`, as Node's `error.code` spells it.
///
/// `None` for a failure that has no errno equivalent: the original's check is `"code" in error`, and a
/// JS error thrown by something other than the filesystem has none, in which case the message is used
/// as it is.
pub fn io_error_code(error: &std::io::Error) -> Option<&'static str> {
    Some(match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        std::io::ErrorKind::IsADirectory => "EISDIR",
        std::io::ErrorKind::NotADirectory => "ENOTDIR",
        _ => return None,
    })
}

/// A standard unified patch over the whole contents, `generateUnifiedPatch`.
#[must_use]
pub fn generate_unified_patch(
    path: &str,
    old_content: &str,
    new_content: &str,
    context_lines: usize,
) -> String {
    let patch = structured_patch(path, old_content, new_content, context_lines);
    format_patch(&patch)
}

/// The display diff over the whole contents, with the first changed line of the new file.
#[must_use]
pub fn generate_diff_string(
    old_content: &str,
    new_content: &str,
    context_lines: usize,
) -> (String, Option<usize>) {
    let line_num_width = count_lines(old_content)
        .max(count_lines(new_content))
        .to_string()
        .len();
    let (output, first_changed_line) = format_display_diff(
        &diff_lines(old_content, new_content),
        1,
        1,
        line_num_width,
        context_lines,
    );
    (output.join("\n"), first_changed_line)
}

/// The diff of an edit, computed only around its replacements.
///
/// Time and memory follow the size of the change instead of the file. The result matches
/// [`generate_diff_string`] and [`generate_unified_patch`] over the whole contents, except that jsdiff
/// may align runs of repeated lines differently within one window.
#[must_use]
pub fn generate_edit_diff(
    path: &str,
    base_content: &str,
    new_content: &str,
    replacements: &[TextReplacement],
    context_lines: usize,
) -> EditDiff {
    let line_num_width = count_lines(base_content)
        .max(count_lines(new_content))
        .to_string()
        .len();
    let skip_marker = format!(" {} ...", " ".repeat(line_num_width));
    let mut output: Vec<String> = Vec::new();
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut first_changed_line = None;
    for window in diff_windows(base_content, replacements) {
        let old_text = slice_units(base_content, window.old_start, window.old_end);
        let new_text = slice_units(new_content, window.new_start, window.new_end);
        let (shown, shown_first) = format_display_diff(
            &diff_lines(old_text, new_text),
            window.old_line + 1,
            window.new_line + 1,
            line_num_width,
            context_lines,
        );
        if first_changed_line.is_none() {
            first_changed_line = shown_first;
        }
        // Both windows around a run of unchanged lines mark it as skipped; the whole-file diff shows
        // one marker.
        let mut shown = shown;
        if output.last() == Some(&skip_marker) && shown.first() == Some(&skip_marker) {
            shown.remove(0);
        }
        output.extend(shown);
        let patch = structured_patch(path, old_text, new_text, context_lines);
        for hunk in patch.hunks {
            hunks.push(Hunk {
                old_start: hunk.old_start + window.old_line as i64,
                old_lines: hunk.old_lines,
                new_start: hunk.new_start + window.new_line as i64,
                new_lines: hunk.new_lines,
                lines: hunk.lines,
            });
        }
    }
    let patch = format_patch(&StructuredPatch {
        old_file_name: path.to_owned(),
        new_file_name: path.to_owned(),
        hunks,
    });
    EditDiff {
        diff: output.join("\n"),
        patch,
        first_changed_line,
    }
}

/// Matching ranges of the old and new contents around one or more replacements.
struct DiffWindow {
    old_start: usize,
    old_end: usize,
    old_line: usize,
    new_start: usize,
    new_end: usize,
    new_line: usize,
}

/// Start of the line that contains `offset`.
fn line_start_before(text: &str, offset: usize) -> usize {
    // A look back from offset 0 would find a line feed at 0, which is not this line's start.
    if offset == 0 {
        return 0;
    }
    last_index_of_at_or_before(text, "\n", offset - 1).map_or(0, |index| index + 1)
}

/// Whole-line windows with margin around the replacements; overlapping windows merge.
///
/// The replacements must be sorted and disjoint, which `apply_edits_to_normalized_content` guarantees
/// before this is called.
fn diff_windows(base_content: &str, replacements: &[TextReplacement]) -> Vec<DiffWindow> {
    let mut windows: Vec<DiffWindow> = Vec::new();
    // Offsets and line counts of the replacements before the current one, plus a line-counting cursor.
    let mut offset_delta: i64 = 0;
    let mut line_delta: i64 = 0;
    let mut cursor_offset = 0;
    let mut cursor_line = 0;
    for replacement in replacements {
        let match_end = replacement.match_index + replacement.match_length;
        let mut start = line_start_before(base_content, replacement.match_index);
        for _ in 0..DIFF_WINDOW_MARGIN_LINES {
            if start == 0 {
                break;
            }
            start = line_start_before(base_content, start - 1);
        }
        let mut end = match_end;
        let total_units = units(base_content);
        for step in 0..=DIFF_WINDOW_MARGIN_LINES {
            if end >= total_units {
                break;
            }
            let from = if step == 0 {
                match_end.saturating_sub(1).max(replacement.match_index)
            } else {
                end
            };
            end = index_or_end(base_content, from, total_units);
        }
        let replacement_offset_delta =
            units(&replacement.new_text) as i64 - replacement.match_length as i64;
        let replacement_line_delta =
            count_line_feeds(&replacement.new_text, 0, units(&replacement.new_text)) as i64
                - count_line_feeds(base_content, replacement.match_index, match_end) as i64;
        let start_i = start as i64;
        let end_i = end as i64;
        match windows.last_mut() {
            Some(previous) if start <= previous.old_end => {
                previous.old_end = previous.old_end.max(end);
                previous.new_end =
                    (previous.old_end as i64 + offset_delta + replacement_offset_delta) as usize;
            }
            _ => {
                cursor_line += count_line_feeds(base_content, cursor_offset, start);
                cursor_offset = start;
                windows.push(DiffWindow {
                    old_start: start,
                    old_end: end,
                    old_line: cursor_line,
                    new_start: (start_i + offset_delta) as usize,
                    new_end: (end_i + offset_delta + replacement_offset_delta) as usize,
                    new_line: (cursor_line as i64 + line_delta) as usize,
                });
            }
        }
        offset_delta += replacement_offset_delta;
        line_delta += replacement_line_delta;
    }
    windows
}

/// `text.indexOf("\n", from) + 1`, or the text's length when there is no further line feed.
fn index_or_end(text: &str, from: usize, total: usize) -> usize {
    match index_of_from(text, "\n", from) {
        Some(index) => index + 1,
        None => total,
    }
}

/// Number of lines as `text.split("\n").length` counts them.
fn count_lines(text: &str) -> usize {
    count_line_feeds(text, 0, units(text)) + 1
}

/// The number of line feeds in `text[..end]` at or after `start`, in units.
fn count_line_feeds(text: &str, start: usize, end: usize) -> usize {
    let slice = slice_units(text, start, end.min(units(text)));
    slice.matches('\n').count()
}

/// One part of a diff: an unchanged run, an addition or a removal.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Change {
    value: String,
    added: bool,
    removed: bool,
}

/// One component of the path jsdiff builds, in the order it was created.
struct Component {
    count: usize,
    added: bool,
    removed: bool,
    previous: Option<usize>,
}

/// A search position on the edit graph: how far into the old text it has reached, and its tail.
#[derive(Clone, Copy)]
struct PathState {
    old_pos: i64,
    last: Option<usize>,
}

/// jsdiff's line diff of two strings.
///
/// Ported statement for statement, including its tie-breaking: on a diagonal where both an addition and
/// a removal are possible it extends the path that has reached farther into the old text, and prefers
/// the removal when they are equal. That choice is what decides which of two equally short alignments a
/// repeated line gets, and so the `-`/`+` order the model reads.
fn diff_lines(old_str: &str, new_str: &str) -> Vec<Change> {
    let old_tokens = tokenize_lines(old_str);
    let new_tokens = tokenize_lines(new_str);
    myers(&old_tokens, &new_tokens)
}

/// The line tokens of a string: each line with its terminator, and the last one without.
fn tokenize_lines(value: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\r' if characters.peek() == Some(&'\n') => {
                current.push('\r');
                current.push('\n');
                characters.next();
                tokens.push(std::mem::take(&mut current));
                continue;
            }
            '\n' => {
                current.push('\n');
                tokens.push(std::mem::take(&mut current));
                continue;
            }
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    // `removeEmpty`: a token is never empty in practice except for the input `""`, and the original
    // filters those rather than comparing them.
    tokens.retain(|token| !token.is_empty());
    tokens
}

/// The Myers walk, as jsdiff's `diffWithOptionsObj` runs it.
fn myers(old_tokens: &[String], new_tokens: &[String]) -> Vec<Change> {
    let mut components: Vec<Component> = Vec::new();
    let old_len = old_tokens.len() as i64;
    let new_len = new_tokens.len() as i64;
    let max_edit_length = old_len + new_len;

    let mut best_path: std::collections::HashMap<i64, PathState> = std::collections::HashMap::new();
    let mut initial = PathState {
        old_pos: -1,
        last: None,
    };
    let mut new_pos = extract_common(&mut initial, new_tokens, old_tokens, 0, &mut components);
    if initial.old_pos + 1 >= old_len && new_pos + 1 >= new_len {
        return build_values(initial.last, new_tokens, old_tokens, &components);
    }
    best_path.insert(0, initial);

    // Once a diagonal has reached the right edge of the edit graph it can be reached in at most that
    // many more edits, so diagonals beyond it are pruned. jsdiff records that by narrowing these two
    // bounds, which is what makes an append-only diff linear rather than quadratic.
    let mut min_diagonal = i64::MIN;
    let mut max_diagonal = i64::MAX;

    let mut edit_length: i64 = 1;
    while edit_length <= max_edit_length {
        let mut diagonal = min_diagonal.max(-edit_length);
        let limit = max_diagonal.min(edit_length);
        while diagonal <= limit {
            let remove_path = best_path.remove(&(diagonal - 1));
            let add_path = best_path.get(&(diagonal + 1)).copied();
            let can_add = add_path.is_some_and(|path| {
                let add_path_new_pos = path.old_pos - diagonal;
                0 <= add_path_new_pos && add_path_new_pos < new_len
            });
            let can_remove = remove_path.is_some_and(|path| path.old_pos + 1 < old_len);
            if !can_add && !can_remove {
                best_path.remove(&diagonal);
                diagonal += 2;
                continue;
            }
            // The candidate that has reached farthest into the old text wins; on a tie the removal
            // does. This is jsdiff's rule, and it is what fixes the order of an ambiguous diff.
            let prefer_add = match (remove_path, add_path) {
                (None, Some(_)) => true,
                (Some(remove), Some(add)) => can_add && remove.old_pos < add.old_pos,
                (Some(_), None) => false,
                (None, None) => unreachable!("both candidates were absent, handled above"),
            };
            let mut base = if prefer_add {
                add_to_path(
                    add_path.expect("an added path is present"),
                    true,
                    false,
                    0,
                    &mut components,
                )
            } else {
                add_to_path(
                    remove_path.expect("a removed path is present"),
                    false,
                    true,
                    1,
                    &mut components,
                )
            };
            new_pos = extract_common(&mut base, new_tokens, old_tokens, diagonal, &mut components);
            if base.old_pos + 1 >= old_len && new_pos + 1 >= new_len {
                return build_values(base.last, new_tokens, old_tokens, &components);
            }
            if base.old_pos + 1 >= old_len {
                max_diagonal = max_diagonal.min(diagonal - 1);
            }
            if new_pos + 1 >= new_len {
                min_diagonal = min_diagonal.max(diagonal + 1);
            }
            best_path.insert(diagonal, base);
            diagonal += 2;
        }
        edit_length += 1;
    }
    // Unreachable: a diff of two finite token lists always terminates within old + new edits. An empty
    // change list is what jsdiff's own loop falls out with only under an edit-length cap, which no
    // caller here passes.
    Vec::new()
}

/// Extends a path over the tokens both sides share, appending one unchanged component.
fn extract_common(
    base: &mut PathState,
    new_tokens: &[String],
    old_tokens: &[String],
    diagonal: i64,
    components: &mut Vec<Component>,
) -> i64 {
    let new_len = new_tokens.len() as i64;
    let old_len = old_tokens.len() as i64;
    let mut old_pos = base.old_pos;
    let mut new_pos = old_pos - diagonal;
    let mut common = 0usize;
    while new_pos + 1 < new_len
        && old_pos + 1 < old_len
        && old_tokens[(old_pos + 1) as usize] == new_tokens[(new_pos + 1) as usize]
    {
        new_pos += 1;
        old_pos += 1;
        common += 1;
    }
    if common > 0 {
        components.push(Component {
            count: common,
            added: false,
            removed: false,
            previous: base.last,
        });
        base.last = Some(components.len() - 1);
    }
    base.old_pos = old_pos;
    new_pos
}

/// A path one edit further on, merging with the tail component when the edit kind repeats.
fn add_to_path(
    path: PathState,
    added: bool,
    removed: bool,
    old_pos_increment: i64,
    components: &mut Vec<Component>,
) -> PathState {
    let previous = path.last;
    let merged = previous.is_some_and(|last| {
        let last = &components[last];
        last.added == added && last.removed == removed
    });
    let (count, previous) = match (merged, previous) {
        (true, Some(last)) => (components[last].count + 1, components[last].previous),
        _ => (1, previous),
    };
    components.push(Component {
        count,
        added,
        removed,
        previous,
    });
    PathState {
        old_pos: path.old_pos + old_pos_increment,
        last: Some(components.len() - 1),
    }
}

/// Walks the component chain into diff parts with their text.
fn build_values(
    last_component: Option<usize>,
    new_tokens: &[String],
    old_tokens: &[String],
    components: &[Component],
) -> Vec<Change> {
    let mut chain = Vec::new();
    let mut cursor = last_component;
    while let Some(index) = cursor {
        chain.push(index);
        cursor = components[index].previous;
    }
    chain.reverse();

    let mut changes = Vec::with_capacity(chain.len());
    let mut new_pos = 0;
    let mut old_pos = 0;
    for index in chain {
        let component = &components[index];
        let value = if component.removed {
            let text = old_tokens[old_pos..old_pos + component.count].concat();
            old_pos += component.count;
            text
        } else {
            let text = new_tokens[new_pos..new_pos + component.count].concat();
            new_pos += component.count;
            if !component.added {
                old_pos += component.count;
            }
            text
        };
        changes.push(Change {
            value,
            added: component.added,
            removed: component.removed,
        });
    }
    changes
}

/// One hunk of a unified patch.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Hunk {
    old_start: i64,
    old_lines: i64,
    new_start: i64,
    new_lines: i64,
    lines: Vec<String>,
}

/// A patch: a file name pair and its hunks.
struct StructuredPatch {
    old_file_name: String,
    new_file_name: String,
    hunks: Vec<Hunk>,
}

/// jsdiff's `structuredPatch`, with both file names the same as every caller here passes them.
fn structured_patch(
    path: &str,
    old_content: &str,
    new_content: &str,
    context: usize,
) -> StructuredPatch {
    // A part per diff run, plus an empty sentinel so a hunk that is still open closes with no trailing
    // context. `lines` is precomputed the way the original caches it on the part.
    let mut parts: Vec<(String, bool, bool, Vec<String>)> = diff_lines(old_content, new_content)
        .into_iter()
        .map(|change| {
            let lines = split_patch_lines(&change.value);
            (change.value, change.added, change.removed, lines)
        })
        .collect();
    parts.push((String::new(), false, false, Vec::new()));

    let mut hunks: Vec<Hunk> = Vec::new();
    let mut old_range_start: i64 = 0;
    let mut new_range_start: i64 = 0;
    let mut cur_range: Vec<String> = Vec::new();
    let mut old_line: i64 = 1;
    let mut new_line: i64 = 1;

    for index in 0..parts.len() {
        let (_, added, removed, lines) = &parts[index];
        let lines = lines.clone();
        if *added || *removed {
            if old_range_start == 0 {
                old_range_start = old_line;
                new_range_start = new_line;
                if index > 0 {
                    let previous = &parts[index - 1].3;
                    if context > 0 {
                        let from = previous.len().saturating_sub(context);
                        cur_range = previous[from..]
                            .iter()
                            .map(|line| format!(" {line}"))
                            .collect();
                    }
                    let skipped = cur_range.len() as i64;
                    old_range_start -= skipped;
                    new_range_start -= skipped;
                }
            }
            for line in &lines {
                cur_range.push(format!("{}{line}", if *added { '+' } else { '-' }));
            }
            if *added {
                new_line += lines.len() as i64;
            } else {
                old_line += lines.len() as i64;
            }
        } else {
            if old_range_start != 0 {
                if lines.len() <= context * 2 && index < parts.len() - 2 {
                    // The unchanged run is short enough to join two changes into one hunk.
                    cur_range.extend(lines.iter().map(|line| format!(" {line}")));
                } else {
                    let context_size = lines.len().min(context);
                    cur_range.extend(lines[..context_size].iter().map(|line| format!(" {line}")));
                    hunks.push(Hunk {
                        old_start: old_range_start,
                        old_lines: old_line - old_range_start + context_size as i64,
                        new_start: new_range_start,
                        new_lines: new_line - new_range_start + context_size as i64,
                        lines: std::mem::take(&mut cur_range),
                    });
                    old_range_start = 0;
                    new_range_start = 0;
                }
            }
            old_line += lines.len() as i64;
            new_line += lines.len() as i64;
        }
    }

    // Every line loses its trailing newline; one that has none gets the "no newline" marker.
    for hunk in &mut hunks {
        let mut index = 0;
        while index < hunk.lines.len() {
            if let Some(stripped) = hunk.lines[index].strip_suffix('\n') {
                hunk.lines[index] = stripped.to_owned();
                index += 1;
            } else {
                hunk.lines
                    .insert(index + 1, "\\ No newline at end of file".to_owned());
                index += 2;
            }
        }
    }

    StructuredPatch {
        old_file_name: path.to_owned(),
        new_file_name: path.to_owned(),
        hunks,
    }
}

/// `splitLines` from jsdiff's patch builder: lines keeping their terminator, the last one without.
fn split_patch_lines(text: &str) -> Vec<String> {
    let has_trailing_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text.split('\n').map(|line| format!("{line}\n")).collect();
    if has_trailing_newline {
        lines.pop();
    } else if let Some(last) = lines.pop() {
        lines.push(last[..last.len() - 1].to_owned());
    }
    lines
}

/// `formatPatch` with `FILE_HEADERS_ONLY`: the two header lines and the hunks.
fn format_patch(patch: &StructuredPatch) -> String {
    let mut out: Vec<String> = vec![
        format!("--- {}", patch.old_file_name),
        format!("+++ {}", patch.new_file_name),
    ];
    for hunk in &patch.hunks {
        // Unified diff quirk: a zero-length side starts one line before where one would expect.
        // <https://www.artima.com/weblogs/viewpost.jsp?thread=164293>
        let old_start = if hunk.old_lines == 0 {
            hunk.old_start - 1
        } else {
            hunk.old_start
        };
        let new_start = if hunk.new_lines == 0 {
            hunk.new_start - 1
        } else {
            hunk.new_start
        };
        out.push(format!(
            "@@ -{},{} +{},{} @@",
            old_start, hunk.old_lines, new_start, hunk.new_lines
        ));
        out.extend(hunk.lines.iter().cloned());
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

/// Formats diff parts as display lines, numbering from the given 1-based old and new lines.
fn format_display_diff(
    parts: &[Change],
    old_start_line: usize,
    new_start_line: usize,
    line_num_width: usize,
    context_lines: usize,
) -> (Vec<String>, Option<usize>) {
    let mut output: Vec<String> = Vec::new();
    let mut old_line_num = old_start_line;
    let mut new_line_num = new_start_line;
    let mut last_was_change = false;
    let mut first_changed_line = None;

    for (index, part) in parts.iter().enumerate() {
        let mut raw: Vec<&str> = part.value.split('\n').collect();
        if raw.last() == Some(&"") {
            raw.pop();
        }

        if part.added || part.removed {
            if first_changed_line.is_none() {
                first_changed_line = Some(new_line_num);
            }
            for line in &raw {
                if part.added {
                    output.push(format!("+{} {line}", pad(new_line_num, line_num_width)));
                    new_line_num += 1;
                } else {
                    output.push(format!("-{} {line}", pad(old_line_num, line_num_width)));
                    old_line_num += 1;
                }
            }
            last_was_change = true;
            continue;
        }

        let next_is_change = parts
            .get(index + 1)
            .is_some_and(|next| next.added || next.removed);
        let has_leading_change = last_was_change;
        if has_leading_change && next_is_change {
            if raw.len() <= context_lines * 2 {
                for line in &raw {
                    output.push(format!(" {} {line}", pad(old_line_num, line_num_width)));
                    old_line_num += 1;
                    new_line_num += 1;
                }
            } else {
                let leading = &raw[..context_lines];
                let trailing = &raw[raw.len() - context_lines..];
                let skipped = raw.len() - leading.len() - trailing.len();
                for line in leading {
                    output.push(format!(" {} {line}", pad(old_line_num, line_num_width)));
                    old_line_num += 1;
                    new_line_num += 1;
                }
                output.push(format!(" {} ...", " ".repeat(line_num_width)));
                old_line_num += skipped;
                new_line_num += skipped;
                for line in trailing {
                    output.push(format!(" {} {line}", pad(old_line_num, line_num_width)));
                    old_line_num += 1;
                    new_line_num += 1;
                }
            }
        } else if has_leading_change {
            let shown = &raw[..raw.len().min(context_lines)];
            let skipped = raw.len() - shown.len();
            for line in shown {
                output.push(format!(" {} {line}", pad(old_line_num, line_num_width)));
                old_line_num += 1;
                new_line_num += 1;
            }
            if skipped > 0 {
                output.push(format!(" {} ...", " ".repeat(line_num_width)));
                old_line_num += skipped;
                new_line_num += skipped;
            }
        } else if next_is_change {
            let skipped = raw.len().saturating_sub(context_lines);
            if skipped > 0 {
                output.push(format!(" {} ...", " ".repeat(line_num_width)));
                old_line_num += skipped;
                new_line_num += skipped;
            }
            for line in &raw[skipped..] {
                output.push(format!(" {} {line}", pad(old_line_num, line_num_width)));
                old_line_num += 1;
                new_line_num += 1;
            }
        } else {
            // Unchanged and adjacent to nothing shown: skipped entirely.
            old_line_num += raw.len();
            new_line_num += raw.len();
        }
        last_was_change = false;
    }

    (output, first_changed_line)
}

/// `String(number).padStart(width, " ")`.
fn pad(value: usize, width: usize) -> String {
    let text = value.to_string();
    if text.len() >= width {
        return text;
    }
    format!("{}{text}", " ".repeat(width - text.len()))
}

/// `text.length`: UTF-16 code units.
fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The byte offset of a UTF-16 code-unit offset, clamped to the text's end.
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

/// `text.substring(start)`.
fn slice_from(text: &str, start: usize) -> &str {
    &text[byte_at(text, start)..]
}

/// `text.substring(start, end)`.
fn slice_units(text: &str, start: usize, end: usize) -> &str {
    let from = byte_at(text, start);
    let to = byte_at(text, end);
    if to <= from {
        return "";
    }
    &text[from..to]
}

/// The character before a unit offset, or `None` at the start.
fn char_before(text: &str, unit: usize) -> Option<char> {
    slice_units(text, 0, unit).chars().next_back()
}

/// `text.indexOf(needle)` in units.
fn index_of(text: &str, needle: &str) -> Option<usize> {
    index_of_from(text, needle, 0)
}

/// `text.indexOf(needle, from)` in units.
fn index_of_from(text: &str, needle: &str, from: usize) -> Option<usize> {
    let start = byte_at(text, from);
    text.get(start..)
        .and_then(|rest| rest.find(needle))
        .map(|index| units(&text[..start + index]))
}

/// `text.lastIndexOf(needle, from)` in units: the last occurrence starting at or before `from`.
fn last_index_of_at_or_before(text: &str, needle: &str, from: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(from.min(units(text)));
    }
    let mut unit = 0;
    let mut previous_end = 0;
    let mut found = None;
    for (index, _) in text.match_indices(needle) {
        unit += units(&text[previous_end..index]);
        previous_end = index;
        if unit > from {
            break;
        }
        found = Some(unit);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_four_line_endings_normalize_to_lf() {
        assert_eq!(normalize_to_lf("a\r\nb\rc\n"), "a\nb\nc\n");
        assert_eq!(normalize_to_lf(""), "");
    }

    #[test]
    fn fuzzy_normalization_folds_typography_and_trailing_space() {
        assert_eq!(
            normalize_for_fuzzy_match("\u{201C}hi\u{201D}  \nend\t"),
            "\"hi\"\nend"
        );
        assert_eq!(normalize_for_fuzzy_match("a\u{2014}b"), "a-b");
        assert_eq!(normalize_for_fuzzy_match("\u{FF41}\u{FF42}"), "ab");
    }

    #[test]
    fn unit_offsets_count_utf16_units_not_bytes() {
        // "😀" is one character, two code units and four bytes; "\u{201C}" is one unit and three bytes.
        let text = "😀\u{201C}x";
        assert_eq!(units(text), 4);
        assert_eq!(slice_units(text, 2, 4), "\u{201C}x");
        assert_eq!(slice_from(text, 2), "\u{201C}x");
        assert_eq!(index_of(text, "x"), Some(3));
        assert_eq!(last_index_of_at_or_before(text, "x", 3), Some(3));
        assert_eq!(last_index_of_at_or_before(text, "x", 2), None);
    }

    #[test]
    fn line_spans_follow_the_original_expression() {
        // `content.match(/[^\n]*\n|[^\n]+/g)`
        let spans: Vec<(usize, usize)> = line_spans("ab\ncd")
            .iter()
            .map(|span| (span.start, span.end))
            .collect();
        assert_eq!(spans, vec![(0, 3), (3, 5)]);
        assert!(line_spans("").is_empty());
    }

    #[test]
    fn splits_bom_and_matches_with_js_whitespace_rules() {
        assert_eq!(normalize_for_fuzzy_match("x \u{FEFF}"), "x");
        assert_eq!(normalize_for_fuzzy_match("x \u{85}"), "x \u{85}");
    }

    #[test]
    fn an_ambiguous_diff_aligns_the_way_jsdiff_does() {
        // Both sides have three lines and one line is shared, so two alignments are equally short. The
        // value below is jsdiff's own: the `generateDiffString` corpus in
        // `tests/fixtures/coding_agent_edit_tools.json` contains this pair, and the Rust engine has to
        // reproduce it rather than an equally valid alternative.
        let (diff, first) = generate_diff_string("a\nx\nb\n", "c\nx\nd\n", 4);
        assert_eq!(diff, "-1 a\n+1 c\n 2 x\n-3 b\n+3 d");
        assert_eq!(first, Some(1));
    }

    #[test]
    fn a_patch_hunk_carries_the_context_and_the_header() {
        let patch = generate_unified_patch("f.txt", "a\nb\nc\n", "a\nB\nc\n", 4);
        assert_eq!(
            patch,
            "--- f.txt\n+++ f.txt\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n"
        );
    }

    #[test]
    fn the_display_diff_numbers_both_sides_and_elides_long_runs() {
        let old: String = (1..=20).map(|index| format!("line{index}\n")).collect();
        let new = old.replace("line10\n", "LINE10\n");
        let (diff, first) = generate_diff_string(&old, &new, 4);
        let lines: Vec<&str> = diff.split('\n').collect();
        // The marker the original writes for a skipped run, from its own expression
        // `\` ${"".padStart(lineNumWidth, " ")} ...\`` with `lineNumWidth` = `String(20).length` = 2.
        let expected_marker = format!(" {} ...", " ".repeat(2));
        assert_eq!(
            lines.first().map(|line| (*line).to_owned()),
            Some(expected_marker)
        );
        assert_eq!(first, Some(10));
        assert!(lines.contains(&"-10 line10"));
        assert!(lines.contains(&"+10 LINE10"));
    }

    #[test]
    fn a_replacement_keeps_the_line_endings_of_the_text_around_it() {
        // The expected text is the original's: it is the `crlf-keep` case of the fixture, recorded by
        // running `applyReplacementsToOriginal` in Node. Offset 3 of "a\nb\nc\n" is the `c`, so the
        // result splices in place rather than replacing a whole line.
        let original = "a\r\nb\r\nc\r\n";
        let spliced = apply_replacements_to_original(
            original,
            &[TextReplacement {
                match_index: 3,
                match_length: 1,
                new_text: "B\nB2".to_owned(),
            }],
        );
        assert_eq!(spliced, "a\r\nbB\r\nB2c\r\n");
        // Text outside the replacement keeps its CRLF bytes, and normalizing gives the normalized
        // replacement's result, which is the property the function exists for.
        assert_eq!(normalize_to_lf(&spliced), "a\nbB\nB2c\n");
    }

    #[test]
    fn an_edit_is_matched_once_and_must_be_unique() {
        let error = apply_edits_to_normalized_content(
            "x\nx\n",
            &[Edit {
                old_text: "x".to_owned(),
                new_text: "y".to_owned(),
            }],
            "f",
        )
        .expect_err("a duplicate must be refused");
        assert_eq!(
            error.message,
            "Found 2 occurrences of the text in f. The text must be unique. Please provide more context to make it unique."
        );
    }

    #[test]
    fn overlapping_edits_are_refused_with_both_indices() {
        let error = apply_edits_to_normalized_content(
            "abcdef\n",
            &[
                Edit {
                    old_text: "abc".to_owned(),
                    new_text: "x".to_owned(),
                },
                Edit {
                    old_text: "cde".to_owned(),
                    new_text: "y".to_owned(),
                },
            ],
            "f",
        )
        .expect_err("overlap");
        assert_eq!(
            error.message,
            "edits[0] and edits[1] overlap in f. Merge them into one edit or target disjoint regions."
        );
    }
}
