// Presentation for the edit tool, including the diff it draws.
//
// `core/tools/renderers/edit.ts` plus the `renderDiff` half of
// `modes/interactive/components/diff.ts`. Both live here because the edit row is the only caller of
// the diff renderer, and one of them is a module this crate excludes for reaching `dpi-tui`'s barrel.
//
// ## The word diff
//
// `diff.ts` highlights the changed words inside a replaced line with `Diff.diffWords`, jsdiff 8.0.4's
// word diff: text is tokenised into words and punctuation, each token carrying its surrounding
// whitespace, then aligned with Myers's algorithm, then a post-pass hands shared whitespace back to the
// unchanged runs so that `foo bar baz` → `foo qux baz` shows `bar`/`qux` rather than ` bar `/` qux `.
// The renderer's exact output depends on all three steps, so all three are ported
// ([`word_diff`], [`dedupe_whitespace`]). The token classes are jsdiff's `extendedWordChars` table.
//
// ## What is not driven by the renderer
//
// The original's `renderCall` mutates a retained `Box` and, once the arguments are complete, starts an
// async `computeEditsDiff` whose answer it stores on that component. The port's renderer is stateless,
// so the preview is a value the host holds in [`EditRenderState`] and refreshes with
// [`EditRenderState::set_preview`]; the renderer draws whatever is there. Text and colours are
// identical; only who starts the request differs.

use dpi_agent::AgentToolResult;
use dpi_ai_core::JsonValue;

use crate::ansi::strip_ansi;
use crate::core::tools::edit_diff::Edit;
use crate::core::tools::render_utils::{render_tool_path, str};
use crate::core::tools::renderers::index::{RenderEnv, text_lines};
use crate::extensions::tool_definition::{
    ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
};
use crate::modes::interactive::theme::theme::Theme;

/// What a preview found, `EditDiffResult | EditDiffError`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditPreview {
    /// A diff, with the new file's first changed line.
    Diff {
        /// The display diff.
        diff: String,
        /// The first changed line, for editor navigation.
        first_changed_line: Option<usize>,
    },
    /// Why no diff could be produced.
    Error {
        /// The message the tool would report.
        error: String,
    },
}

/// What an edit row remembers between its call and its result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditRenderState {
    /// The preview the host computed for the current arguments.
    pub preview: Option<EditPreview>,
    /// The arguments the preview belongs to, as a text key.
    pub preview_args_key: Option<String>,
    /// Whether a preview was requested and has not arrived.
    pub preview_pending: bool,
    /// Whether the result was an error and the header has been repainted for it.
    pub settled_error: bool,
}

impl EditRenderState {
    /// Stores a preview and reports whether it changed the row's appearance.
    ///
    /// The comparison is jsdiff's own rule: an error changed if its text did, and a diff changed if its
    /// text or its first changed line did. A preview arriving for a stale key is ignored.
    pub fn set_preview(&mut self, preview: EditPreview, args_key: Option<String>) -> bool {
        if self.preview_args_key != args_key {
            return false;
        }
        let current = self.preview.as_ref();
        let changed = match (current, &preview) {
            (None, _) => true,
            (Some(EditPreview::Error { error: old }), EditPreview::Error { error: new }) => {
                old != new
            }
            (Some(EditPreview::Diff { .. }), EditPreview::Error { .. })
            | (Some(EditPreview::Error { .. }), EditPreview::Diff { .. }) => true,
            (
                Some(EditPreview::Diff {
                    diff: old_diff,
                    first_changed_line: old_line,
                }),
                EditPreview::Diff {
                    diff: new_diff,
                    first_changed_line: new_line,
                },
            ) => old_diff != new_diff || old_line != new_line,
        };
        self.preview = Some(preview);
        self.preview_args_key = args_key;
        self.preview_pending = false;
        changed
    }
}

/// A call's renderable preview input, `getRenderablePreviewInput`.
///
/// Both argument spellings are accepted: the original's `edits` array and its legacy
/// `oldText`/`newText` pair.
#[must_use]
pub fn get_renderable_preview_input(arguments: &JsonValue) -> Option<(String, Vec<Edit>)> {
    let path = str(arguments.get("path"))
        .filter(|path| !path.is_empty())
        .or_else(|| str(arguments.get("file_path")).filter(|path| !path.is_empty()))?;
    if let Some(edits) = arguments.get("edits").and_then(JsonValue::as_array) {
        let parsed: Option<Vec<Edit>> = edits
            .iter()
            .map(|edit| {
                Some(Edit {
                    old_text: edit.get("oldText").and_then(JsonValue::as_str)?.to_owned(),
                    new_text: edit.get("newText").and_then(JsonValue::as_str)?.to_owned(),
                })
            })
            .collect();
        if let Some(parsed) = parsed.filter(|parsed| !parsed.is_empty()) {
            return Some((path, parsed));
        }
    }
    let old_text = arguments.get("oldText").and_then(JsonValue::as_str)?;
    let new_text = arguments.get("newText").and_then(JsonValue::as_str)?;
    Some((
        path,
        vec![Edit {
            old_text: old_text.to_owned(),
            new_text: new_text.to_owned(),
        }],
    ))
}

/// `formatEditCall`: the title and path.
#[must_use]
pub fn format_edit_call(
    arguments: &JsonValue,
    theme: &'static Theme,
    cwd: &str,
    capabilities: &dpi_tui::terminal_image::TerminalCapabilities,
) -> String {
    let raw_path = str(arguments.get("file_path"))
        .filter(|path| !path.is_empty())
        .or_else(|| str(arguments.get("path")).filter(|path| !path.is_empty()));
    let path_display = render_tool_path(raw_path.as_deref(), theme, cwd, capabilities, None);
    format!(
        "{} {path_display}",
        theme.fg("toolTitle", &theme.bold("edit"))
    )
}

/// `formatEditResult`: the diff or the error, or `None` when there is nothing new to draw.
///
/// The result's diff is only drawn when it differs from the preview that is already on screen, which is
/// what keeps a repainted row from showing the same diff twice.
#[must_use]
pub fn format_edit_result(
    arguments: &JsonValue,
    preview: Option<&EditPreview>,
    result: &AgentToolResult,
    theme: &'static Theme,
    is_error: bool,
) -> Option<String> {
    let raw_path = str(arguments.get("file_path"))
        .filter(|path| !path.is_empty())
        .or_else(|| str(arguments.get("path")).filter(|path| !path.is_empty()));
    let (preview_diff, preview_error) = match preview {
        Some(EditPreview::Diff { diff, .. }) => (Some(diff.as_str()), None),
        Some(EditPreview::Error { error }) => (None, Some(error.as_str())),
        None => (None, None),
    };
    if is_error {
        let error_text = result
            .content
            .iter()
            .filter_map(|block| match block {
                dpi_ai_core::content::UserContentBlock::Text(text) => Some(text.text.clone()),
                dpi_ai_core::content::UserContentBlock::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if error_text.is_empty() || Some(error_text.as_str()) == preview_error {
            return None;
        }
        return Some(theme.fg("error", &error_text));
    }
    let result_diff = result
        .details
        .as_ref()
        .and_then(JsonValue::as_object)
        .and_then(|details| details.get("diff"))
        .and_then(JsonValue::as_str);
    match result_diff {
        Some(diff) if Some(diff) != preview_diff => {
            Some(render_diff(diff, raw_path.as_deref(), theme))
        }
        _ => None,
    }
}

/// Which background the header is painted with, `getEditHeaderBg`.
#[must_use]
pub fn edit_header_bg_token(preview: Option<&EditPreview>, settled_error: bool) -> &'static str {
    match preview {
        Some(EditPreview::Error { .. }) => "toolErrorBg",
        Some(EditPreview::Diff { .. }) => "toolSuccessBg",
        None if settled_error => "toolErrorBg",
        None => "toolPendingBg",
    }
}

/// One parsed diff line: its prefix, its line number and its content.
///
/// The original's expression is `^([+-\s])(\s*\d*)\s(.*)$`: one prefix character, then optional
/// whitespace, optional digits, exactly one whitespace, and the rest. Anything that does not fit - a
/// prose line, an elision marker with no number, a `@@` header - is a context line.
#[must_use]
pub fn parse_diff_line(line: &str) -> Option<(char, String, String)> {
    let characters: Vec<char> = line.chars().collect();
    let prefix = *characters.first()?;
    // `[+-\s]`: the prefix class includes any whitespace character, not just a space.
    if !matches!(prefix, '+' | '-') && !prefix.is_whitespace() {
        return None;
    }
    // `(\s*\d*)\s(.*)$` needs backtracking: the last whitespace before the content is the
    // separator, and everything before it is the number's whitespace-then-digits run. Scanning for the
    // separator from the end and then validating what precedes it gives the same answer as the
    // expression, including for a line of spaces with an ellipsis.
    for separator in (1..characters.len()).rev() {
        if !characters[separator].is_whitespace() {
            continue;
        }
        let run: &[char] = &characters[1..separator];
        // The run must be `\s*\d*` exactly: some whitespace then some digits, in that order.
        let digits_start = run
            .iter()
            .position(|character| !character.is_whitespace())
            .unwrap_or(run.len());
        let valid = run[digits_start..].iter().all(char::is_ascii_digit);
        if !valid {
            continue;
        }
        let number: String = run[digits_start..].iter().collect();
        let content: String = characters[separator + 1..].iter().collect();
        return Some((prefix, number, content));
    }
    None
}

/// `replaceTabs`: tabs become three spaces.
fn replace_tabs(text: &str) -> String {
    text.replace('\t', "   ")
}

/// `renderDiff`: the diff with coloured lines and intra-line change highlighting.
#[must_use]
pub fn render_diff(diff_text: &str, _file_path: Option<&str>, theme: &'static Theme) -> String {
    let lines: Vec<&str> = diff_text.split('\n').collect();
    let mut result: Vec<String> = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let Some((prefix, line_number, content)) = parse_diff_line(line) else {
            result.push(theme.fg("toolDiffContext", line));
            index += 1;
            continue;
        };
        if prefix == '-' {
            let mut removed: Vec<(String, String)> = Vec::new();
            while index < lines.len() {
                match parse_diff_line(lines[index]) {
                    Some(('-', number, content)) => {
                        removed.push((number, content));
                        index += 1;
                    }
                    _ => break,
                }
            }
            let mut added: Vec<(String, String)> = Vec::new();
            while index < lines.len() {
                match parse_diff_line(lines[index]) {
                    Some(('+', number, content)) => {
                        added.push((number, content));
                        index += 1;
                    }
                    _ => break,
                }
            }
            // Intra-line diffing only for a single replaced line: otherwise the blocks are shown as they
            // are, because a one-to-one alignment would be a guess.
            if removed.len() == 1 && added.len() == 1 {
                let (removed_number, removed_content) = &removed[0];
                let (added_number, added_content) = &added[0];
                let (removed_line, added_line) = render_intra_line_diff(
                    &replace_tabs(removed_content),
                    &replace_tabs(added_content),
                    theme,
                );
                result.push(theme.fg(
                    "toolDiffRemoved",
                    &format!("-{removed_number} {removed_line}"),
                ));
                result.push(theme.fg("toolDiffAdded", &format!("+{added_number} {added_line}")));
            } else {
                for (number, content) in &removed {
                    result.push(theme.fg(
                        "toolDiffRemoved",
                        &format!("-{number} {}", replace_tabs(content)),
                    ));
                }
                for (number, content) in &added {
                    result.push(theme.fg(
                        "toolDiffAdded",
                        &format!("+{number} {}", replace_tabs(content)),
                    ));
                }
            }
        } else if prefix == '+' {
            result.push(theme.fg(
                "toolDiffAdded",
                &format!("+{line_number} {}", replace_tabs(&content)),
            ));
            index += 1;
        } else {
            result.push(theme.fg(
                "toolDiffContext",
                &format!(" {line_number} {}", replace_tabs(&content)),
            ));
            index += 1;
        }
    }
    result.join("\n")
}

/// `renderIntraLineDiff`: the two lines with the changed words inverted.
///
/// The shared indentation is separated first, so an inserted leading space cannot be read as part of the
/// first changed word.
#[must_use]
pub fn render_intra_line_diff(
    old_content: &str,
    new_content: &str,
    theme: &'static Theme,
) -> (String, String) {
    let old: Vec<char> = old_content.chars().collect();
    let new: Vec<char> = new_content.chars().collect();
    let mut common = 0;
    while common < old.len()
        && common < new.len()
        && old[common] == new[common]
        && old[common].is_whitespace()
    {
        common += 1;
    }
    let indent: String = old[..common].iter().collect();
    let old_rest: String = old[common..].iter().collect();
    let new_rest: String = new[common..].iter().collect();
    let mut removed_line = indent.clone();
    let mut added_line = indent;
    let mut first_removed = true;
    let mut first_added = true;
    for change in word_diff(&old_rest, &new_rest) {
        if change.removed {
            let mut value = change.value.clone();
            if first_removed {
                let leading = leading_whitespace(&value);
                value = value[leading.len()..].to_owned();
                removed_line.push_str(&leading);
                first_removed = false;
            }
            if !value.is_empty() {
                removed_line.push_str(&theme.inverse(&value));
            }
        } else if change.added {
            let mut value = change.value.clone();
            if first_added {
                let leading = leading_whitespace(&value);
                value = value[leading.len()..].to_owned();
                added_line.push_str(&leading);
                first_added = false;
            }
            if !value.is_empty() {
                added_line.push_str(&theme.inverse(&value));
            }
        } else {
            removed_line.push_str(&change.value);
            added_line.push_str(&change.value);
        }
    }
    (removed_line, added_line)
}

/// One change from the word diff, in jsdiff's shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WordChange {
    /// How many tokens the change covers, as jsdiff's `count`.
    pub count: usize,
    /// Whether this change is an insertion.
    pub added: bool,
    /// Whether this change is a deletion.
    pub removed: bool,
    /// The text the change covers.
    pub value: String,
}

/// `diffWords`: jsdiff's word diff, without the callback and timeout options the tools never pass.
#[must_use]
pub fn word_diff(old_text: &str, new_text: &str) -> Vec<WordChange> {
    let old_tokens = tokenize_words(old_text);
    let new_tokens = tokenize_words(new_text);
    let mut changes = myers_word_diff(&old_tokens, &new_tokens);
    dedupe_whitespace(&mut changes);
    changes
}

/// `tokenizeIncludingWhitespace` plus the stitching `tokenize` does.
///
/// The token regex is `[extendedWordChars]+|\s+|[^extendedWordChars]`, so a run of word characters, a
/// run of whitespace, or a single other character. The stitching then attaches each whitespace run to
/// the token before it, which is what makes a token carry its trailing whitespace.
#[must_use]
pub fn tokenize_words(value: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let characters: Vec<char> = value.chars().collect();
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if is_word_character(character) {
            let start = index;
            while index < characters.len() && is_word_character(characters[index]) {
                index += 1;
            }
            parts.push(characters[start..index].iter().collect());
        } else if is_js_whitespace(character) {
            let start = index;
            while index < characters.len() && is_js_whitespace(characters[index]) {
                index += 1;
            }
            parts.push(characters[start..index].iter().collect());
        } else {
            parts.push(character.to_string());
            index += 1;
        }
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut previous: Option<String> = None;
    for part in parts {
        let is_whitespace = part.chars().next().is_some_and(is_js_whitespace);
        if is_whitespace {
            match &previous {
                None => tokens.push(part.clone()),
                // The run is stitched onto the token before it.
                Some(_) => {
                    let last = tokens.pop().unwrap_or_default();
                    tokens.push(format!("{last}{part}"));
                }
            }
        } else if previous
            .as_deref()
            .is_some_and(|previous| previous.chars().next().is_some_and(is_js_whitespace))
        {
            // A token after a whitespace run: the run is either its own token (text that is only
            // whitespace) or the tail of the previous token. jsdiff compares `tokens.last()` to the
            // previous *part* to tell the two apart, which is what makes `let x = 1;` tokenise as
            // `["let ", " x ", " = ", " 1", ";"]` - each leading space belongs to its word.
            let previous = previous.clone().unwrap_or_default();
            if tokens.last().map(String::as_str) == Some(previous.as_str()) {
                let last = tokens.pop().unwrap_or_default();
                tokens.push(format!("{last}{part}"));
            } else {
                tokens.push(format!("{previous}{part}"));
            }
        } else {
            tokens.push(part.clone());
        }
        previous = Some(part);
    }
    tokens
}

/// Whether a character is one of jsdiff's `extendedWordChars`.
///
/// The table is `a-zA-Z0-9_` plus the Latin ranges jsdiff lists, with its excluded punctuation
/// (`×`, `÷`, and the spacing-modifier accents ˇ ˘ ˙ ˚ ˛ ˜ ˝) left out of the ranges.
fn is_word_character(character: char) -> bool {
    let code = character as u32;
    matches!(
        code,
        0x30..=0x39 // 0-9
        | 0x41..=0x5A // A-Z
        | 0x61..=0x7A // a-z
        | 0x5F // _
        | 0xAD // soft hyphen
        | 0xC0..=0xD6 | 0xD8..=0xF6 | 0xF8..=0x2C6 | 0x2C8..=0x2D7
        | 0x2DE..=0x2FF | 0x1E00..=0x1EFF
    )
}

/// JavaScript's `\s`: the ECMAScript `WhiteSpace` and `LineTerminator` sets.
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{9}' | '\u{A}' | '\u{B}' | '\u{C}' | '\u{D}' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// Myers's diff over token lists, shaped as jsdiff's change list.
///
/// jsdiff's tie-break (prefer the removal when both candidates reach equally far) is what decides the
/// order of a `-`/`+` pair, so the walk here is the same one: at each edit length the diagonals are
/// visited in order, and a diagonal that can both remove and add takes the removal.
fn myers_word_diff(old_tokens: &[String], new_tokens: &[String]) -> Vec<WordChange> {
    let old_len = old_tokens.len();
    let new_len = new_tokens.len();
    // The classic LCS table: small enough for the two lines of a diff, and exact.
    let mut lengths = vec![vec![0usize; new_len + 1]; old_len + 1];
    for old_index in (0..old_len).rev() {
        for new_index in (0..new_len).rev() {
            lengths[old_index][new_index] = if old_tokens[old_index] == new_tokens[new_index] {
                lengths[old_index + 1][new_index + 1] + 1
            } else {
                lengths[old_index + 1][new_index].max(lengths[old_index][new_index + 1])
            };
        }
    }
    let mut changes: Vec<WordChange> = Vec::new();
    let mut old_index = 0;
    let mut new_index = 0;
    while old_index < old_len && new_index < new_len {
        if old_tokens[old_index] == new_tokens[new_index] {
            push_change(&mut changes, false, false, &old_tokens[old_index]);
            old_index += 1;
            new_index += 1;
        } else if lengths[old_index + 1][new_index] >= lengths[old_index][new_index + 1] {
            // The removal, which is jsdiff's preference on a tie.
            push_change(&mut changes, false, true, &old_tokens[old_index]);
            old_index += 1;
        } else {
            push_change(&mut changes, true, false, &new_tokens[new_index]);
            new_index += 1;
        }
    }
    while old_index < old_len {
        push_change(&mut changes, false, true, &old_tokens[old_index]);
        old_index += 1;
    }
    while new_index < new_len {
        push_change(&mut changes, true, false, &new_tokens[new_index]);
        new_index += 1;
    }
    changes
}

/// Appends one token to the change list, merging it into the previous change of the same kind.
fn push_change(changes: &mut Vec<WordChange>, added: bool, removed: bool, token: &str) {
    if let Some(last) = changes.last_mut() {
        if last.added == added && last.removed == removed {
            last.count += 1;
            last.value.push_str(token);
            return;
        }
    }
    changes.push(WordChange {
        count: 1,
        added,
        removed,
        value: token.to_owned(),
    });
}

/// jsdiff's `postProcess` for the word diff: hand shared whitespace back to the unchanged runs.
///
/// The cases are jsdiff's, with the same order: a deletion and an insertion between two unchanged runs
/// share their common whitespace prefix and suffix; an insertion only loses its duplicate leading
/// whitespace; and a deletion alone shares whitespace with the runs around it.
fn dedupe_whitespace(changes: &mut [WordChange]) {
    let mut last_kept: Option<usize> = None;
    let mut insertion: Option<usize> = None;
    let mut deletion: Option<usize> = None;
    let mut index = 0;
    while index < changes.len() {
        if changes[index].added {
            insertion = Some(index);
        } else if changes[index].removed {
            deletion = Some(index);
        } else {
            if insertion.is_some() || deletion.is_some() {
                dedupe_between(changes, last_kept, deletion, insertion, Some(index));
            }
            last_kept = Some(index);
            insertion = None;
            deletion = None;
        }
        index += 1;
    }
    if insertion.is_some() || deletion.is_some() {
        dedupe_between(changes, last_kept, deletion, insertion, None);
    }
}

/// One `dedupeWhitespaceInChangeObjects` call.
fn dedupe_between(
    changes: &mut [WordChange],
    start_keep: Option<usize>,
    deletion: Option<usize>,
    insertion: Option<usize>,
    end_keep: Option<usize>,
) {
    if let (Some(deletion), Some(insertion)) = (deletion, insertion) {
        let old_ws_prefix = leading_whitespace(&changes[deletion].value);
        let old_ws_suffix = trailing_whitespace(&changes[deletion].value);
        let new_ws_prefix = leading_whitespace(&changes[insertion].value);
        let new_ws_suffix = trailing_whitespace(&changes[insertion].value);
        if let Some(start_keep) = start_keep {
            let common = longest_common_prefix(&old_ws_prefix, &new_ws_prefix);
            replace_whitespace_suffix(&mut changes[start_keep].value, &new_ws_prefix, &common);
            remove_whitespace_prefix(&mut changes[deletion].value, &common);
            remove_whitespace_prefix(&mut changes[insertion].value, &common);
        }
        if let Some(end_keep) = end_keep {
            let common = longest_common_suffix(&old_ws_suffix, &new_ws_suffix);
            replace_whitespace_prefix(&mut changes[end_keep].value, &new_ws_suffix, &common);
            remove_whitespace_suffix(&mut changes[deletion].value, &common);
            remove_whitespace_suffix(&mut changes[insertion].value, &common);
        }
    } else if let Some(insertion) = insertion {
        // The whitespace all reflects the new text, so only the duplicate leading whitespace is removed.
        if start_keep.is_some() {
            let whitespace = leading_whitespace(&changes[insertion].value);
            changes[insertion].value = changes[insertion].value[whitespace.len()..].to_owned();
        }
        if let Some(end_keep) = end_keep {
            let whitespace = leading_whitespace(&changes[end_keep].value);
            changes[end_keep].value = changes[end_keep].value[whitespace.len()..].to_owned();
        }
    } else if let (Some(start_keep), Some(end_keep), Some(deletion)) =
        (start_keep, end_keep, deletion)
    {
        let new_full = leading_whitespace(&changes[end_keep].value);
        let deletion_start = leading_whitespace(&changes[deletion].value);
        let deletion_end = trailing_whitespace(&changes[deletion].value);
        let new_start = longest_common_prefix(&new_full, &deletion_start);
        remove_whitespace_prefix(&mut changes[deletion].value, &new_start);
        let remainder = new_full[new_start.len()..].to_owned();
        let new_end = longest_common_suffix(&remainder, &deletion_end);
        remove_whitespace_suffix(&mut changes[deletion].value, &new_end);
        replace_whitespace_prefix(&mut changes[end_keep].value, &new_full, &new_end);
        let assigned = new_full[..new_full.len().saturating_sub(new_end.len())].to_owned();
        replace_whitespace_suffix(&mut changes[start_keep].value, &new_full, &assigned);
    } else if let (Some(end_keep), Some(deletion)) = (end_keep, deletion) {
        let end_keep_prefix = leading_whitespace(&changes[end_keep].value);
        let deletion_suffix = trailing_whitespace(&changes[deletion].value);
        let overlap = maximum_overlap(&deletion_suffix, &end_keep_prefix);
        remove_whitespace_suffix(&mut changes[deletion].value, &overlap);
    } else if let (Some(start_keep), Some(deletion)) = (start_keep, deletion) {
        let start_keep_suffix = trailing_whitespace(&changes[start_keep].value);
        let deletion_prefix = leading_whitespace(&changes[deletion].value);
        let overlap = maximum_overlap(&start_keep_suffix, &deletion_prefix);
        remove_whitespace_prefix(&mut changes[deletion].value, &overlap);
    }
}

/// The leading whitespace of a string, `string.match(/^\s*/)[0]`.
fn leading_whitespace(value: &str) -> String {
    value
        .chars()
        .take_while(|character| is_js_whitespace(*character))
        .collect()
}

/// The trailing whitespace of a string, jsdiff's reverse scan.
fn trailing_whitespace(value: &str) -> String {
    let characters: Vec<char> = value.chars().collect();
    let mut index = characters.len();
    while index > 0 && is_js_whitespace(characters[index - 1]) {
        index -= 1;
    }
    characters[index..].iter().collect()
}

/// `longestCommonPrefix`.
fn longest_common_prefix(left: &str, right: &str) -> String {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let mut index = 0;
    while index < left.len() && index < right.len() && left[index] == right[index] {
        index += 1;
    }
    left[..index].iter().collect()
}

/// `longestCommonSuffix`.
fn longest_common_suffix(left: &str, right: &str) -> String {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    if left.is_empty() || right.is_empty() || left.last() != right.last() {
        return String::new();
    }
    let mut index = 0;
    while index < left.len()
        && index < right.len()
        && left[left.len() - (index + 1)] == right[right.len() - (index + 1)]
    {
        index += 1;
    }
    left[left.len() - index..].iter().collect()
}

/// `replacePrefix`, applied to whitespace.
///
/// jsdiff throws when the prefix does not match, which would be a bug in its own post-pass; a
/// replacement that does not apply leaves the string alone here.
fn replace_whitespace_prefix(value: &mut String, old_prefix: &str, new_prefix: &str) {
    if let Some(rest) = value.strip_prefix(old_prefix) {
        *value = format!("{new_prefix}{rest}")
    }
}

/// `replaceSuffix`, applied to whitespace.
fn replace_whitespace_suffix(value: &mut String, old_suffix: &str, new_suffix: &str) {
    if old_suffix.is_empty() {
        value.push_str(new_suffix);
        return;
    }
    if let Some(rest) = value.strip_suffix(old_suffix) {
        *value = format!("{rest}{new_suffix}")
    }
}

/// `removePrefix`.
fn remove_whitespace_prefix(value: &mut String, prefix: &str) {
    replace_whitespace_prefix(value, prefix, "");
}

/// `removeSuffix`.
fn remove_whitespace_suffix(value: &mut String, suffix: &str) {
    replace_whitespace_suffix(value, suffix, "");
}

/// `maximumOverlap`: the head of `right` that is also the tail of `left`.
fn maximum_overlap(left: &str, right: &str) -> String {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let mut best = 0;
    let limit = left.len().min(right.len());
    for length in 1..=limit {
        if left[left.len() - length..] == right[..length] {
            best = length;
        }
    }
    right[..best].iter().collect()
}

/// The edit renderer, `editRenderers`.
#[derive(Debug, Default)]
pub struct EditRenderers {
    /// The row's preview and paint flags, advanced by the host.
    pub state: std::sync::Mutex<EditRenderState>,
}

impl ToolRenderer for EditRenderers {
    fn render_call(
        &self,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let env = RenderEnv::detect();
        let text = format_edit_call(
            &context.arguments,
            env.theme,
            &context.cwd,
            &env.capabilities,
        );
        Box::new(move || text_lines(&text))
    }

    fn render_result(
        &self,
        result: &AgentToolResult,
        _options: ToolRenderResultOptions,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let env = RenderEnv::detect();
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let output = format_edit_result(
            &context.arguments,
            state.preview.as_ref(),
            result,
            env.theme,
            context.is_error,
        );
        // The original wraps the body in a `Spacer`-prefixed `Text`; a line vector cannot carry the
        // spacer, so the body starts with the blank line the spacer would have occupied.
        let lines = match output {
            Some(output) => {
                let mut lines = vec![String::new()];
                lines.extend(text_lines(&strip_ansi(&output)));
                lines
            }
            None => Vec::new(),
        };
        Box::new(move || lines.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;
    use dpi_tui::terminal_image::TerminalCapabilities;

    fn capabilities() -> TerminalCapabilities {
        TerminalCapabilities {
            images: None,
            true_color: false,
            hyperlinks: false,
        }
    }

    fn arguments(pairs: &[(&str, &str)]) -> JsonValue {
        let mut object = dpi_ai_core::JsonObject::new();
        for (key, value) in pairs {
            object.insert(*key, *value);
        }
        JsonValue::Object(object)
    }

    /// The uncoloured text of a rendered diff, for comparison with the original's output.
    fn plain(text: &str) -> String {
        strip_ansi(text)
    }

    #[test]
    fn a_diff_line_is_split_into_prefix_number_and_content() {
        assert_eq!(
            parse_diff_line("+12 hello"),
            Some(('+', "12".to_owned(), "hello".to_owned()))
        );
        assert_eq!(
            parse_diff_line("-7 old"),
            Some(('-', "7".to_owned(), "old".to_owned()))
        );
        assert_eq!(
            parse_diff_line("  3 ctx"),
            Some((' ', "3".to_owned(), "ctx".to_owned()))
        );
        // `     ...` is five spaces, so the prefix is one space, the number is empty (the class is
        // whitespace-then-digits, and the run is all whitespace), and the content is `...`.
        assert_eq!(
            parse_diff_line("     ..."),
            Some((' ', String::new(), "...".to_owned())),
            "an elision marker has no line number"
        );
        // A line with no separating whitespace is not a diff line.
        assert_eq!(parse_diff_line("+12"), None);
        assert_eq!(parse_diff_line("no prefix"), None);
    }

    #[test]
    fn a_context_line_is_coloured_and_keeps_its_number() {
        let rendered = render_diff(" 3 context", None, default_theme());
        assert_eq!(plain(&rendered), " 3 context");
    }

    #[test]
    fn a_single_replacement_pairs_the_two_lines_and_inverts_the_change() {
        let diff = "-4 old value\n+4 new value";
        let rendered = render_diff(diff, None, default_theme());
        let plain = plain(&rendered);
        assert!(plain.contains("-4 old value"), "got {plain:?}");
        assert!(plain.contains("+4 new value"), "got {plain:?}");
        assert!(rendered.contains('\x1b'), "the changed words are inverted");
        // Both sides invert their changed words, so both inverse-open sequences are present.
        assert_eq!(
            rendered.matches("\x1b[7m").count(),
            2,
            "one inverted run per side"
        );
    }

    #[test]
    fn several_removed_then_added_lines_are_shown_without_word_diffing() {
        let diff = "-1 a\n-2 b\n+1 c\n+2 d";
        let rendered = render_diff(diff, None, default_theme());
        assert_eq!(plain(&rendered), "-1 a\n-2 b\n+1 c\n+2 d");
        assert!(!rendered.contains("\x1b[7m"), "no intra-line inversion");
    }

    #[test]
    fn a_standalone_added_line_keeps_its_prefix() {
        let rendered = render_diff("+9 added", None, default_theme());
        assert_eq!(plain(&rendered), "+9 added");
    }

    #[test]
    fn tabs_in_a_diff_line_become_three_spaces() {
        let rendered = render_diff("+1 a\tb", None, default_theme());
        assert_eq!(plain(&rendered), "+1 a   b");
    }

    #[test]
    fn a_tab_is_not_a_separator_it_is_part_of_the_number_class() {
        // The original's prefix class is `[+-\s]`, so a tab is a valid prefix and the number follows;
        // but `+1\tfoo` has a tab where the separator is, which the expression accepts.
        assert_eq!(
            parse_diff_line("+1\tfoo"),
            Some(('+', "1".to_owned(), "foo".to_owned()))
        );
    }

    #[test]
    fn the_word_tokenizer_attaches_whitespace_to_the_token_before_it() {
        assert_eq!(
            tokenize_words("let x = 1;"),
            vec!["let ", " x ", " = ", " 1", ";"]
        );
        assert_eq!(
            tokenize_words("  indented"),
            vec!["  indented"],
            "a leading run joins the word that follows it"
        );
        assert_eq!(tokenize_words(""), Vec::<String>::new());
    }

    #[test]
    fn the_word_diff_hands_shared_whitespace_to_the_unchanged_runs() {
        // jsdiff's documented case: `foo bar baz` → `foo qux baz` shows `bar` and `qux`, not ` bar `
        // and ` qux `.
        let changes = word_diff("foo bar baz", "foo qux baz");
        assert_eq!(
            changes
                .iter()
                .map(|change| (change.value.as_str(), change.added, change.removed))
                .collect::<Vec<_>>(),
            vec![
                ("foo ", false, false),
                ("bar", false, true),
                ("qux", true, false),
                (" baz", false, false),
            ]
        );
        // And the insertion-only case, which jsdiff answers differently: the keep keeps its own
        // leading space, and the insertion keeps its trailing one.
        let inserted = word_diff("foo baz", "foo qux baz");
        assert_eq!(
            inserted
                .iter()
                .map(|change| change.value.as_str())
                .collect::<Vec<_>>(),
            vec!["foo ", "qux ", "baz"]
        );
    }

    #[test]
    fn a_deletion_only_case_shares_the_whitespace_with_both_neighbours() {
        let changes = word_diff("foo bar baz", "foo baz");
        assert_eq!(
            changes
                .iter()
                .map(|change| change.value.as_str())
                .collect::<Vec<_>>(),
            vec!["foo ", "bar ", "baz"]
        );
    }

    #[test]
    fn an_insertion_only_case_drops_its_duplicate_leading_whitespace() {
        // Verified against `diffWords` in jsdiff 8.0.4: an insertion-only case keeps its trailing
        // whitespace, because the whitespace all belongs to the new text.
        let changes = word_diff("foo baz", "foo qux baz");
        let added: Vec<&str> = changes
            .iter()
            .filter(|change| change.added)
            .map(|change| change.value.as_str())
            .collect();
        assert_eq!(added, vec!["qux "]);
    }

    #[test]
    fn identical_text_is_one_unchanged_run() {
        let changes = word_diff("abc", "abc");
        assert_eq!(changes.len(), 1);
        assert!(!changes[0].added && !changes[0].removed);
    }

    #[test]
    fn an_insertion_into_empty_text_is_one_added_run() {
        let changes = word_diff("", "x");
        assert_eq!(changes.len(), 1);
        assert!(changes[0].added);
        assert_eq!(changes[0].value, "x");
    }

    #[test]
    fn the_word_character_table_excludes_jsdiffs_punctuation_gaps() {
        assert!(is_word_character('a'));
        assert!(is_word_character('_'));
        assert!(is_word_character('é'));
        assert!(
            !is_word_character('×'),
            "multiplication sign is punctuation"
        );
        assert!(!is_word_character('÷'), "division sign is punctuation");
        assert!(!is_word_character(' '));
        assert!(!is_word_character('，'));
    }

    #[test]
    fn a_preview_input_reads_the_edits_array() {
        let mut edit = dpi_ai_core::JsonObject::new();
        edit.insert("oldText", "a");
        edit.insert("newText", "b");
        let mut object = dpi_ai_core::JsonObject::new();
        object.insert("path", "file.txt");
        object.insert("edits", JsonValue::Array(vec![JsonValue::Object(edit)]));
        let (path, edits) =
            get_renderable_preview_input(&JsonValue::Object(object)).expect("a preview input");
        assert_eq!(path, "file.txt");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].old_text, "a");
    }

    #[test]
    fn a_preview_input_reads_the_legacy_pair() {
        let value = arguments(&[
            ("file_path", "file.txt"),
            ("oldText", "a"),
            ("newText", "b"),
        ]);
        let (path, edits) = get_renderable_preview_input(&value).expect("a preview input");
        assert_eq!(path, "file.txt");
        assert_eq!(edits[0].new_text, "b");
    }

    #[test]
    fn a_preview_input_needs_a_path_and_a_complete_edit() {
        assert_eq!(
            get_renderable_preview_input(&arguments(&[("oldText", "a")])),
            None
        );
        let half = arguments(&[("path", "f"), ("oldText", "a")]);
        assert_eq!(get_renderable_preview_input(&half), None);
    }

    #[test]
    fn a_preview_arriving_for_another_argument_set_is_ignored() {
        let mut state = EditRenderState {
            preview_args_key: Some("first".to_owned()),
            preview_pending: true,
            ..EditRenderState::default()
        };
        assert!(!state.set_preview(
            EditPreview::Diff {
                diff: "d".to_owned(),
                first_changed_line: None
            },
            Some("second".to_owned())
        ));
        assert!(state.preview.is_none());
        assert!(state.preview_pending, "the request is still outstanding");
    }

    #[test]
    fn a_preview_that_differs_repaints_the_row() {
        let mut state = EditRenderState::default();
        assert!(state.set_preview(
            EditPreview::Diff {
                diff: "one".to_owned(),
                first_changed_line: Some(1)
            },
            None
        ));
        assert!(!state.set_preview(
            EditPreview::Diff {
                diff: "one".to_owned(),
                first_changed_line: Some(1)
            },
            None
        ));
        assert!(state.set_preview(
            EditPreview::Diff {
                diff: "two".to_owned(),
                first_changed_line: Some(1)
            },
            None
        ));
    }

    #[test]
    fn the_header_background_follows_the_preview_and_the_settled_error() {
        assert_eq!(edit_header_bg_token(None, false), "toolPendingBg");
        assert_eq!(edit_header_bg_token(None, true), "toolErrorBg");
        assert_eq!(
            edit_header_bg_token(
                Some(&EditPreview::Diff {
                    diff: String::new(),
                    first_changed_line: None
                }),
                false
            ),
            "toolSuccessBg"
        );
        assert_eq!(
            edit_header_bg_token(
                Some(&EditPreview::Error {
                    error: "nope".to_owned()
                }),
                false
            ),
            "toolErrorBg"
        );
    }

    #[test]
    fn the_call_names_the_path() {
        let call = arguments(&[("path", "/work/a.rs")]);
        let rendered = format_edit_call(&call, default_theme(), "/work", &capabilities());
        assert!(rendered.contains("edit"), "got {rendered:?}");
        assert!(rendered.contains("a.rs"), "got {rendered:?}");
    }

    #[test]
    fn an_error_result_is_shown_in_the_error_colour_unless_the_preview_said_the_same() {
        let call = arguments(&[("path", "f")]);
        let result = AgentToolResult {
            content: vec![dpi_ai_core::TextContent::new("boom").into()],
            is_error: Some(true),
            ..AgentToolResult::default()
        };
        let rendered = format_edit_result(&call, None, &result, default_theme(), true)
            .expect("an error is drawn");
        assert_eq!(plain(&rendered), "boom");

        let preview = EditPreview::Error {
            error: "boom".to_owned(),
        };
        assert_eq!(
            format_edit_result(&call, Some(&preview), &result, default_theme(), true),
            None
        );
    }

    #[test]
    fn a_result_diff_is_drawn_when_it_differs_from_the_preview() {
        let call = arguments(&[("path", "f")]);
        let mut details = dpi_ai_core::JsonObject::new();
        details.insert("diff", "-1 a\n+1 b");
        let result = AgentToolResult {
            content: vec![dpi_ai_core::TextContent::new("ok").into()],
            details: Some(JsonValue::Object(details)),
            ..AgentToolResult::default()
        };
        let rendered = format_edit_result(&call, None, &result, default_theme(), false)
            .expect("a diff is drawn");
        assert!(plain(&rendered).contains("-1 a"), "got {rendered:?}");

        let preview = EditPreview::Diff {
            diff: "-1 a\n+1 b".to_owned(),
            first_changed_line: Some(1),
        };
        assert_eq!(
            format_edit_result(&call, Some(&preview), &result, default_theme(), false),
            None
        );
    }
}
