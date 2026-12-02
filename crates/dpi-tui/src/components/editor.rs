// The multi-line prompt editor, ported from packages/tui/src/components/editor.ts.
//
// The buffer is one `String` per logical line plus a cursor `(line, byte column)`. The original
// keeps one string and a UTF-16 code-unit offset; a byte offset is the unit every Rust slice needs,
// and because all movement and deletion is grapheme-driven the visible positions are the same. The
// oracle records the cursor as a byte offset for exactly this reason.
//
// Two structural decisions the port had to make:
//
//   * `render` takes `&self` in the component contract, while the original's `render` assigns the
//     scroll offset and the last layout width. Those three mutable rendering fields are `Cell`s, so
//     a frame can still update the state the next key reads.
//   * The original reads `tui.terminal.rows` from the renderer. A [`RenderHandle`] here only asks
//     for a frame, so the row count comes from [`Editor::set_terminal_rows`], defaulting to 24. The
//     host sets it on mount and on resize; without it the viewport and page size use 24 rows.
//
// There is no horizontal scrolling: text is word-wrapped to the layout width, so keeping the cursor
// visible means choosing the vertical window (and letting the wrap place the cursor row). That is
// the original's behaviour, not an omission.
//
// The dropdown is [`SelectList`], the crate's port of select-list.ts, rather than a copy of it; the
// editor only supplies items, a layout and its theme.
//
// Autocomplete is synchronous. The original debounces requests with `setTimeout`, awaits a provider
// promise and drops stale responses through an `AbortController`; with no timers or async runtime
// the provider is asked directly and its answer is used immediately. The 20 ms attachment debounce
// therefore does not exist as a delay: it only ever changed when the same request ran, not what it
// produced.

use crate::autocomplete::{is_autocomplete_separator, is_token_wrapper};
use crate::component::{
    CURSOR_MARKER, Component, MouseButton, MouseEvent, MouseEventType, MouseResult,
    render_fake_cursor,
};
use crate::components::select_list::{
    SelectItem, SelectList, SelectListLayoutOptions, SelectListTheme,
};
use crate::history::{KillDirection, KillRing, UndoStack};
use crate::keybindings::get_keybindings;
use crate::keys::{KeyId, decode_printable_key, matches_key};
use crate::render_handle::RenderHandle;
use crate::transform::{is_cjk_cluster, is_whitespace_char, slice_by_column};
use crate::width::{graphemes, visible_width};
use crate::word_navigation::{
    WordNavigationOptions, WordSegment, find_word_backward, find_word_forward, word_segments,
};
use std::any::Any;
use std::cell::Cell;
use std::rc::Rc;

/// Characters that open a completion token, e.g. the `@` in `@src/foo`.
const DEFAULT_AUTOCOMPLETE_TRIGGER_CHARACTERS: [char; 2] = ['@', '#'];
/// Label column bounds for the slash-command menu.
const SLASH_COMMAND_MIN_PRIMARY_COLUMN_WIDTH: usize = 12;
const SLASH_COMMAND_MAX_PRIMARY_COLUMN_WIDTH: usize = 32;
/// Default terminal rows when no host supplied a row count.
const DEFAULT_TERMINAL_ROWS: usize = 24;

/// One text segment, the original's `Intl.SegmentData`.
///
/// `index` is a byte offset into the segmented text. Paste markers are merged into a single segment
/// with `text` holding the whole marker, which is what makes them atomic for the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// The segment's text; a merged paste marker's whole text.
    pub text: String,
    /// Byte offset of the segment in the segmented text.
    pub index: usize,
}

/// A word-wrap chunk and the byte range of the logical line it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextChunk {
    /// The chunk's text, without the line break that follows it.
    pub text: String,
    /// Byte offset of the chunk's first character in the logical line.
    pub start: usize,
    /// Byte offset just past the chunk's last character.
    pub end: usize,
}

/// A paste marker found in the buffer, e.g. `[paste #1 +12 lines]`.
struct PasteMarker<'a> {
    /// Byte length of the whole marker.
    len: usize,
    id: u32,
    /// The ` (+\d+ lines|\d+ chars)` suffix including its leading space, empty when absent.
    suffix: &'a str,
}

/// Parse a marker that starts at the beginning of `text`.
fn paste_marker(text: &str) -> Option<PasteMarker<'_>> {
    let rest = text.strip_prefix("[paste #")?;
    let digits_end = rest.find(|ch: char| !ch.is_ascii_digit())?;
    if digits_end == 0 {
        return None;
    }
    let id: u32 = rest[..digits_end].parse().ok()?;
    let after_id = &rest[digits_end..];
    let (suffix, body) = if let Some(after_space) = after_id.strip_prefix(' ') {
        let suffix_len = parse_marker_suffix(after_space)?;
        (&after_id[..1 + suffix_len], &after_space[suffix_len..])
    } else {
        ("", after_id)
    };
    if !body.starts_with(']') {
        return None;
    }
    Some(PasteMarker {
        len: text.len() - body.len() + 1,
        id,
        suffix,
    })
}

/// Length of a ` (+\d+ lines|\d+ chars)` suffix body, without the leading space.
fn parse_marker_suffix(text: &str) -> Option<usize> {
    let (plus, rest) = match text.strip_prefix('+') {
        Some(rest) => (1, rest),
        None => (0, text),
    };
    let digits_end = rest.find(|ch: char| !ch.is_ascii_digit())?;
    if digits_end == 0 {
        return None;
    }
    let tail = &rest[digits_end..];
    let unit = if plus == 1 { " lines" } else { " chars" };
    if !tail.starts_with(unit) {
        return None;
    }
    Some(plus + digits_end + unit.len())
}

/// Whether a segment is a whole paste marker.
fn is_paste_marker(segment: &str) -> bool {
    segment.len() >= 10 && paste_marker(segment).is_some_and(|marker| marker.len == segment.len())
}

/// Byte spans of every marker whose id is registered.
fn marker_spans(text: &str, valid_ids: &[u32]) -> Vec<(usize, usize)> {
    if valid_ids.is_empty() || !text.contains("[paste #") {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut search_from = 0;
    while let Some(offset) = text[search_from..].find("[paste #") {
        let start = search_from + offset;
        match paste_marker(&text[start..]) {
            Some(marker) => {
                if valid_ids.contains(&marker.id) {
                    spans.push((start, start + marker.len));
                }
                search_from = start + marker.len;
            }
            None => search_from = start + 1,
        }
    }
    spans
}

/// Grapheme clusters with paste markers merged into single atomic segments.
fn grapheme_segments(text: &str, valid_ids: &[u32]) -> Vec<Segment> {
    let markers = marker_spans(text, valid_ids);
    let mut segments = Vec::new();
    let mut offset = 0;
    let mut marker_index = 0;
    for grapheme in graphemes(text) {
        let start = offset;
        offset += grapheme.len();
        while marker_index < markers.len() && markers[marker_index].1 <= start {
            marker_index += 1;
        }
        if let Some((marker_start, marker_end)) = markers.get(marker_index).copied() {
            if start >= marker_start && start < marker_end {
                if start == marker_start {
                    segments.push(Segment {
                        text: text[marker_start..marker_end].to_string(),
                        index: marker_start,
                    });
                }
                continue;
            }
        }
        segments.push(Segment {
            text: grapheme.to_string(),
            index: start,
        });
    }
    segments
}

/// Word segments with paste markers merged into single atomic segments.
fn word_segments_with_markers(text: &str, valid_ids: &[u32]) -> Vec<WordSegment> {
    let markers = marker_spans(text, valid_ids);
    let base = word_segments(text);
    if markers.is_empty() {
        return base;
    }
    let mut result = Vec::with_capacity(base.len());
    let mut offset = 0;
    let mut marker_index = 0;
    for segment in base {
        let start = offset;
        offset += segment.text.len();
        while marker_index < markers.len() && markers[marker_index].1 <= start {
            marker_index += 1;
        }
        let marker = markers.get(marker_index).copied();
        if let Some((marker_start, marker_end)) = marker {
            if start >= marker_start && start < marker_end {
                if start == marker_start {
                    result.push(WordSegment {
                        text: text[marker_start..marker_end].to_string(),
                        is_word_like: false,
                    });
                }
                continue;
            }
        }
        result.push(segment);
    }
    result
}

/// Split a line into word-wrapped chunks.
///
/// Wraps at word boundaries when possible and falls back to grapheme-level wrapping for words
/// longer than the available width. `pre_segmented` lets the editor pass paste-marker-aware
/// segmentation; without it the plain grapheme segmenter is used, matching the exported
/// `wordWrapLine`.
pub fn word_wrap_line(
    line: &str,
    max_width: usize,
    pre_segmented: Option<&[Segment]>,
) -> Vec<TextChunk> {
    if line.is_empty() || max_width == 0 {
        return vec![TextChunk {
            text: String::new(),
            start: 0,
            end: 0,
        }];
    }
    if visible_width(line) <= max_width {
        return vec![TextChunk {
            text: line.to_string(),
            start: 0,
            end: line.len(),
        }];
    }

    let plain;
    let segments: &[Segment] = match pre_segmented {
        Some(segments) => segments,
        None => {
            plain = grapheme_segments(line, &[]);
            &plain
        }
    };

    let mut chunks = Vec::new();
    let mut current_width = 0usize;
    let mut chunk_start = 0usize;
    let mut wrap_opp: Option<(usize, usize)> = None;

    for (index, segment) in segments.iter().enumerate() {
        let grapheme = segment.text.as_str();
        let grapheme_width = visible_width(grapheme);
        let char_index = segment.index;
        let is_ws = !is_paste_marker(grapheme) && is_whitespace_segment(grapheme);

        if current_width + grapheme_width > max_width {
            if let Some((opp_index, opp_width)) = wrap_opp {
                if current_width - opp_width + grapheme_width <= max_width {
                    chunks.push(TextChunk {
                        text: line[chunk_start..opp_index].to_string(),
                        start: chunk_start,
                        end: opp_index,
                    });
                    chunk_start = opp_index;
                    current_width -= opp_width;
                }
            } else if chunk_start < char_index {
                chunks.push(TextChunk {
                    text: line[chunk_start..char_index].to_string(),
                    start: chunk_start,
                    end: char_index,
                });
                chunk_start = char_index;
                current_width = 0;
            }
            wrap_opp = None;
        }

        if grapheme_width > max_width {
            // A single atomic segment wider than the whole line, e.g. a paste marker in a narrow
            // terminal. The split is visual only; the marker stays one unit for editing.
            let sub_chunks = word_wrap_line(grapheme, max_width, None);
            let last_index = sub_chunks.len() - 1;
            for sub in &sub_chunks[..last_index] {
                chunks.push(TextChunk {
                    text: sub.text.clone(),
                    start: char_index + sub.start,
                    end: char_index + sub.end,
                });
            }
            let last = &sub_chunks[last_index];
            chunk_start = char_index + last.start;
            current_width = visible_width(&last.text);
            wrap_opp = None;
            continue;
        }

        current_width += grapheme_width;

        let next = segments.get(index + 1);
        if is_ws
            && next.is_some_and(|next| {
                is_paste_marker(&next.text) || !is_whitespace_segment(&next.text)
            })
        {
            wrap_opp = next.map(|next| (next.index, current_width));
        } else if !is_ws {
            if let Some(next) = next {
                if !is_whitespace_segment(&next.text) {
                    let is_cjk = !is_paste_marker(grapheme) && is_cjk_cluster(grapheme);
                    let next_is_cjk = !is_paste_marker(&next.text) && is_cjk_cluster(&next.text);
                    if is_cjk || next_is_cjk {
                        wrap_opp = Some((next.index, current_width));
                    }
                }
            }
        }
    }

    chunks.push(TextChunk {
        text: line[chunk_start..].to_string(),
        start: chunk_start,
        end: line.len(),
    });
    chunks
}

/// `isWhitespaceChar` applied to a whole segment: the original uses `/\s/.test`, so any whitespace
/// character inside the segment makes it whitespace.
fn is_whitespace_segment(segment: &str) -> bool {
    segment.chars().any(is_whitespace_char)
}

/// Whether a segment is typed like a word: `/[a-zA-Z0-9.\-_]/`, or a CJK cluster.
fn is_word_typing_segment(segment: &str) -> bool {
    segment
        .chars()
        .any(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
        || is_cjk_cluster(segment)
}

/// Trim JavaScript whitespace from the start, as `String.prototype.trimStart` does.
fn trim_start(text: &str) -> &str {
    text.trim_start_matches(is_whitespace_char)
}

/// A one-row snapshot of the editor, the original's `EditorState`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EditorSnapshot {
    lines: Vec<String>,
    cursor_line: usize,
    cursor_col: usize,
    pastes: Vec<(u32, String)>,
    paste_counter: u32,
}

/// A logical cursor position, used for the history draft.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CursorState {
    lines: Vec<String>,
    cursor_line: usize,
    cursor_col: usize,
}

/// One row of laid-out text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LayoutLine {
    text: String,
    has_cursor: bool,
    cursor_pos: Option<usize>,
}

/// A visual line: the part of a logical line that one layout row shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VisualLine {
    logical_line: usize,
    start_col: usize,
    length: usize,
}

/// Where the cursor was placed after leaving history browsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorPlacement {
    Start,
    End,
}

/// Which autocomplete menu is open, matching `"regular" | "force"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutocompleteMode {
    Regular,
    Force,
}

/// The last editing action, used to coalesce typing into one undo unit and to join kills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastAction {
    Kill,
    Yank,
    TypeWord,
}

/// Character-jump mode state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JumpDirection {
    Forward,
    Backward,
}

/// What confirming an autocomplete menu did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmResult {
    None,
    Applied,
    Submit,
}

/// Optional custom renderer for the editor's top border (`(width, hidden_line_count, border_color)`).
pub type TopBorderRenderer = Rc<dyn Fn(usize, usize, &dyn Fn(&str) -> String) -> String>;

/// The completion types are defined by [`crate::autocomplete`] and re-exported here, where the editor
/// uses them: the combined provider and the editor's dropdown must agree on the type.
pub use crate::autocomplete::{
    AutocompleteItem, AutocompleteProvider, AutocompleteSuggestions, CompletionResult,
};

/// A callback receiving the editor's text, for submit and change notifications.
pub type EditorTextCallback = Box<dyn FnMut(&str)>;

/// A painter applied to a string, used by the border and the dropdown theme.
pub type StringPainter = Rc<dyn Fn(&str) -> String>;

/// Styling hooks for the editor: the rules above and below the text, and the dropdown's theme.
#[derive(Clone)]
pub struct EditorTheme {
    /// Paints the horizontal rules above and below the text.
    pub border_color: StringPainter,
    /// Styling for the autocomplete dropdown.
    pub select_list: SelectListTheme,
}

/// A theme that styles nothing, which is also the default.
pub fn plain_select_list_theme() -> SelectListTheme {
    let identity: Rc<dyn Fn(&str) -> String> = Rc::new(|text| text.to_string());
    SelectListTheme {
        selected_prefix: Rc::clone(&identity),
        selected_text: Rc::clone(&identity),
        description: Rc::clone(&identity),
        scroll_info: Rc::clone(&identity),
        no_match: identity,
    }
}

impl Default for EditorTheme {
    fn default() -> Self {
        Self {
            border_color: Rc::new(|text| text.to_string()),
            select_list: plain_select_list_theme(),
        }
    }
}

/// Construction options, mirroring the original's `EditorOptions`.
#[derive(Debug, Clone, Copy)]
pub struct EditorOptions {
    /// Columns of padding on each side of the text.
    pub padding_x: usize,
    /// Maximum autocomplete rows; clamped to 3..=20.
    pub autocomplete_max_visible: usize,
}

impl Default for EditorOptions {
    fn default() -> Self {
        Self {
            padding_x: 0,
            autocomplete_max_visible: 5,
        }
    }
}

/// The multi-line prompt editor.
pub struct Editor {
    lines: Vec<String>,
    /// Byte offset into `lines[cursor_line]`, always on a char boundary.
    cursor_line: usize,
    cursor_col: usize,
    focused: bool,
    render_handle: Option<RenderHandle>,
    theme: EditorTheme,
    border_color: Rc<dyn Fn(&str) -> String>,
    top_border_renderer: Option<TopBorderRenderer>,
    padding_x: usize,
    /// Rows the host reports for the terminal; the original reads `tui.terminal.rows`.
    terminal_rows: usize,
    /// Width the last frame wrapped at, read by cursor movement and mouse hit-testing.
    last_width: Cell<usize>,
    rendered_visible_line_count: Cell<usize>,
    rendered_autocomplete_height: Cell<usize>,
    scroll_offset: Cell<usize>,
    autocomplete_provider: Option<Box<dyn AutocompleteProvider>>,
    autocomplete_trigger_characters: Vec<char>,
    autocomplete_list: Option<SelectList>,
    autocomplete_state: Option<AutocompleteMode>,
    autocomplete_prefix: String,
    autocomplete_max_visible: usize,
    pastes: Vec<(u32, String)>,
    paste_counter: u32,
    paste_buffer: String,
    is_in_paste: bool,
    history: Vec<String>,
    /// `-1` when not browsing; otherwise an index into [`Self::history`].
    history_index: i64,
    history_draft: Option<CursorState>,
    kill_ring: KillRing,
    last_action: Option<LastAction>,
    jump_mode: Option<JumpDirection>,
    preferred_visual_col: Option<usize>,
    snapped_from_cursor_col: Option<usize>,
    undo_stack: UndoStack<EditorSnapshot>,
    /// Called with the submitted text.
    pub on_submit: Option<EditorTextCallback>,
    /// Called with the whole text after every change.
    pub on_change: Option<EditorTextCallback>,
    /// When set, Enter does not submit.
    pub disable_submit: bool,
}

impl Editor {
    /// An empty editor with the given theme and options.
    pub fn new(theme: EditorTheme, options: EditorOptions) -> Self {
        let padding_x = options.padding_x;
        let max_visible = options.autocomplete_max_visible.clamp(3, 20);
        Self {
            lines: vec![String::new()],
            cursor_line: 0,
            cursor_col: 0,
            focused: false,
            render_handle: None,
            border_color: Rc::clone(&theme.border_color),
            top_border_renderer: None,
            theme,
            padding_x,
            terminal_rows: DEFAULT_TERMINAL_ROWS,
            last_width: Cell::new(80),
            rendered_visible_line_count: Cell::new(1),
            rendered_autocomplete_height: Cell::new(0),
            scroll_offset: Cell::new(0),
            autocomplete_provider: None,
            autocomplete_trigger_characters: DEFAULT_AUTOCOMPLETE_TRIGGER_CHARACTERS.to_vec(),
            autocomplete_list: None,
            autocomplete_state: None,
            autocomplete_prefix: String::new(),
            autocomplete_max_visible: max_visible,
            pastes: Vec::new(),
            paste_counter: 0,
            paste_buffer: String::new(),
            is_in_paste: false,
            history: Vec::new(),
            history_index: -1,
            history_draft: None,
            kill_ring: KillRing::new(),
            last_action: None,
            jump_mode: None,
            preferred_visual_col: None,
            snapped_from_cursor_col: None,
            undo_stack: UndoStack::new(),
            on_submit: None,
            on_change: None,
            disable_submit: false,
        }
    }

    /// Attach the handle used to request frames.
    pub fn set_render_handle(&mut self, handle: Option<RenderHandle>) {
        self.render_handle = handle;
    }

    /// Tell the editor how many rows the terminal has, for its viewport and page size.
    pub fn set_terminal_rows(&mut self, rows: usize) {
        self.terminal_rows = rows.max(1);
    }

    /// How many rows the editor believes the terminal has.
    pub fn terminal_rows(&self) -> usize {
        self.terminal_rows
    }

    /// The horizontal padding.
    pub fn padding_x(&self) -> usize {
        self.padding_x
    }

    /// Set the horizontal padding, requesting a frame when it changes.
    pub fn set_padding_x(&mut self, padding: usize) {
        if self.padding_x != padding {
            self.padding_x = padding;
            self.request_render();
        }
    }

    /// The maximum number of autocomplete rows.
    pub fn autocomplete_max_visible(&self) -> usize {
        self.autocomplete_max_visible
    }

    /// Set the maximum number of autocomplete rows, clamped to 3..=20 like the original.
    pub fn set_autocomplete_max_visible(&mut self, max_visible: usize) {
        let new_max = max_visible.clamp(3, 20);
        if self.autocomplete_max_visible != new_max {
            self.autocomplete_max_visible = new_max;
            self.request_render();
        }
    }

    /// Replace the border painter.
    pub fn set_border_color(&mut self, color: Option<StringPainter>) {
        self.border_color = color.unwrap_or_else(|| Rc::clone(&self.theme.border_color));
        self.request_render();
    }

    /// Install an optional custom renderer for the top border rule.
    pub fn set_top_border_renderer(&mut self, renderer: Option<TopBorderRenderer>) {
        self.top_border_renderer = renderer;
        self.request_render();
    }

    /// Install the completion provider and its trigger characters.
    pub fn set_autocomplete_provider(&mut self, provider: Box<dyn AutocompleteProvider>) {
        self.cancel_autocomplete();
        self.set_autocomplete_trigger_characters(provider.trigger_characters());
        self.autocomplete_provider = Some(provider);
    }

    /// Whether a completion menu is open.
    pub fn is_showing_autocomplete(&self) -> bool {
        self.autocomplete_state.is_some()
    }

    /// Add a prompt to the up/down history, moving a duplicate to the front.
    pub fn add_to_history(&mut self, text: &str) {
        let trimmed = crate::js_string::trim(text);
        if trimmed.is_empty() {
            return;
        }
        let trimmed = trimmed.to_string();
        if let Some(existing) = self.history.iter().position(|entry| *entry == trimmed) {
            self.history.remove(existing);
        }
        self.history.insert(0, trimmed);
        if self.history.len() > 100 {
            self.history.pop();
        }
    }

    /// The current text.
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    /// The text with paste markers replaced by their content.
    pub fn expanded_text(&self) -> String {
        self.expand_paste_markers(&self.text())
    }

    /// The logical lines.
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// The cursor as `(line, byte column)`.
    pub fn cursor(&self) -> (usize, usize) {
        (self.cursor_line, self.cursor_col)
    }

    /// Replace the whole text, keeping the change undoable.
    pub fn set_text(&mut self, text: &str) {
        self.cancel_autocomplete();
        self.last_action = None;
        self.exit_history_browsing();
        let normalized = normalize_text(text);
        if self.text() != normalized {
            self.push_undo_snapshot();
        }
        self.pastes.clear();
        self.paste_counter = 0;
        self.set_text_internal(&normalized, CursorPlacement::End);
    }

    /// Insert text at the cursor as one undoable change.
    pub fn insert_text_at_cursor(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.cancel_autocomplete();
        self.push_undo_snapshot();
        self.last_action = None;
        self.exit_history_browsing();
        self.insert_text_at_cursor_internal(text);
    }

    /// Ask the renderer for a frame, if one is attached.
    fn request_render(&self) {
        if let Some(handle) = &self.render_handle {
            handle.request_render();
        }
    }

    /// The registered paste ids, for marker-aware segmentation.
    fn valid_paste_ids(&self) -> Vec<u32> {
        self.pastes.iter().map(|(id, _)| *id).collect()
    }

    /// Grapheme segments with paste markers merged.
    fn segment_graphemes(&self, text: &str) -> Vec<Segment> {
        grapheme_segments(text, &self.valid_paste_ids())
    }

    /// Word segments with paste markers merged.
    fn segment_words(&self, text: &str) -> Vec<WordSegment> {
        word_segments_with_markers(text, &self.valid_paste_ids())
    }

    fn current_line(&self) -> &str {
        self.lines.get(self.cursor_line).map_or("", String::as_str)
    }

    /// The text before and after the cursor on the current line.
    fn split_at_cursor(&self) -> (&str, &str) {
        self.current_line().split_at(self.cursor_col)
    }

    fn is_editor_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    fn is_on_first_visual_line(&self) -> bool {
        let visual_lines = self.build_visual_line_map(self.last_width.get());
        self.find_current_visual_line(&visual_lines) == 0
    }

    fn is_on_last_visual_line(&self) -> bool {
        let visual_lines = self.build_visual_line_map(self.last_width.get());
        self.find_current_visual_line(&visual_lines) == visual_lines.len() - 1
    }

    fn notify_change(&mut self) {
        let text = self.text();
        if let Some(on_change) = self.on_change.as_mut() {
            on_change(&text);
        }
    }

    fn navigate_history(&mut self, direction: i64) {
        self.last_action = None;
        if self.history.is_empty() {
            return;
        }
        let new_index = self.history_index - direction;
        if new_index < -1 || new_index >= self.history.len() as i64 {
            return;
        }

        if self.history_index == -1 && new_index >= 0 {
            self.push_undo_snapshot();
            self.history_draft = Some(CursorState {
                lines: self.lines.clone(),
                cursor_line: self.cursor_line,
                cursor_col: self.cursor_col,
            });
        }

        self.history_index = new_index;
        if new_index == -1 {
            if let Some(draft) = self.history_draft.take() {
                self.lines = draft.lines;
                self.cursor_line = draft.cursor_line;
                self.cursor_col = draft.cursor_col;
                self.preferred_visual_col = None;
                self.snapped_from_cursor_col = None;
                self.scroll_offset.set(0);
                self.notify_change();
            } else {
                self.set_text_internal("", CursorPlacement::Start);
            }
        } else {
            let entry = self.history[new_index as usize].clone();
            let placement = if direction == -1 {
                CursorPlacement::Start
            } else {
                CursorPlacement::End
            };
            self.set_text_internal(&entry, placement);
        }
    }

    fn exit_history_browsing(&mut self) {
        self.history_index = -1;
        self.history_draft = None;
    }

    /// Replace the text without touching history state, as `navigateHistory` needs.
    fn set_text_internal(&mut self, text: &str, placement: CursorPlacement) {
        let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        self.lines = if lines.is_empty() {
            vec![String::new()]
        } else {
            lines
        };
        self.cursor_line = if placement == CursorPlacement::Start {
            0
        } else {
            self.lines.len() - 1
        };
        let col = if placement == CursorPlacement::Start {
            0
        } else {
            self.lines[self.cursor_line].len()
        };
        self.set_cursor_col(col);
        self.scroll_offset.set(0);
        self.notify_change();
    }

    fn render_top_border(&self, width: usize, hidden_line_count: usize) -> String {
        if let Some(renderer) = &self.top_border_renderer {
            return renderer(width, hidden_line_count, &*self.border_color);
        }
        let border = if hidden_line_count > 0 {
            create_scroll_border('↑', hidden_line_count, width)
        } else {
            "─".repeat(width)
        };
        (self.border_color)(&border)
    }

    fn render_bottom_border(&self, width: usize, hidden_line_count: usize) -> String {
        let border = if hidden_line_count > 0 {
            create_scroll_border('↓', hidden_line_count, width)
        } else {
            "─".repeat(width)
        };
        (self.border_color)(&border)
    }

    fn layout_text(&self, content_width: usize) -> Vec<LayoutLine> {
        let mut layout_lines = Vec::new();

        if self.lines.is_empty() || (self.lines.len() == 1 && self.lines[0].is_empty()) {
            layout_lines.push(LayoutLine {
                text: String::new(),
                has_cursor: true,
                cursor_pos: Some(0),
            });
            return layout_lines;
        }

        for (index, line) in self.lines.iter().enumerate() {
            let is_current_line = index == self.cursor_line;
            if visible_width(line) <= content_width {
                layout_lines.push(LayoutLine {
                    text: line.clone(),
                    has_cursor: is_current_line,
                    cursor_pos: is_current_line.then_some(self.cursor_col),
                });
                continue;
            }

            let segments = self.segment_graphemes(line);
            let chunks = word_wrap_line(line, content_width, Some(&segments));
            let last_chunk_index = chunks.len() - 1;
            for (chunk_index, chunk) in chunks.iter().enumerate() {
                let mut has_cursor = false;
                let mut adjusted = 0usize;
                if is_current_line {
                    if chunk_index == last_chunk_index {
                        has_cursor = self.cursor_col >= chunk.start;
                        if has_cursor {
                            adjusted = self.cursor_col - chunk.start;
                        }
                    } else {
                        has_cursor = self.cursor_col >= chunk.start && self.cursor_col < chunk.end;
                        if has_cursor {
                            adjusted = (self.cursor_col - chunk.start).min(chunk.text.len());
                        }
                    }
                }
                layout_lines.push(LayoutLine {
                    text: chunk.text.clone(),
                    has_cursor,
                    cursor_pos: has_cursor.then_some(adjusted),
                });
            }
        }

        layout_lines
    }

    fn build_visual_line_map(&self, width: usize) -> Vec<VisualLine> {
        let mut visual_lines = Vec::new();
        for (index, line) in self.lines.iter().enumerate() {
            let line_len = line.len();
            if line_len == 0 {
                visual_lines.push(VisualLine {
                    logical_line: index,
                    start_col: 0,
                    length: 0,
                });
            } else if visible_width(line) <= width {
                visual_lines.push(VisualLine {
                    logical_line: index,
                    start_col: 0,
                    length: line_len,
                });
            } else {
                let segments = self.segment_graphemes(line);
                for chunk in word_wrap_line(line, width, Some(&segments)) {
                    visual_lines.push(VisualLine {
                        logical_line: index,
                        start_col: chunk.start,
                        length: chunk.end - chunk.start,
                    });
                }
            }
        }
        visual_lines
    }

    fn find_visual_line_at(&self, visual_lines: &[VisualLine], line: usize, col: usize) -> usize {
        for (index, visual) in visual_lines.iter().enumerate() {
            if visual.logical_line != line {
                continue;
            }
            let is_last_segment_of_line = index == visual_lines.len() - 1
                || visual_lines
                    .get(index + 1)
                    .is_none_or(|next| next.logical_line != visual.logical_line);
            if col < visual.start_col {
                continue;
            }
            let offset = col - visual.start_col;
            if offset < visual.length || (is_last_segment_of_line && offset == visual.length) {
                return index;
            }
        }
        visual_lines.len().saturating_sub(1)
    }

    fn find_current_visual_line(&self, visual_lines: &[VisualLine]) -> usize {
        self.find_visual_line_at(visual_lines, self.cursor_line, self.cursor_col)
    }

    fn move_cursor(&mut self, delta_line: isize, delta_col: isize) {
        self.last_action = None;
        let visual_lines = self.build_visual_line_map(self.last_width.get());
        let current_visual_line = self.find_current_visual_line(&visual_lines);

        if delta_line != 0 {
            let target = current_visual_line as isize + delta_line;
            if target >= 0 && (target as usize) < visual_lines.len() {
                self.move_to_visual_line(&visual_lines, current_visual_line, target as usize);
            }
        }

        if delta_col != 0 {
            if delta_col > 0 {
                if self.cursor_col < self.current_line().len() {
                    let after = &self.current_line()[self.cursor_col..];
                    let first = self.segment_graphemes(after).into_iter().next();
                    let step = first.map_or(1, |segment| segment.text.len());
                    self.set_cursor_col(self.cursor_col + step);
                } else if self.cursor_line < self.lines.len() - 1 {
                    self.cursor_line += 1;
                    self.set_cursor_col(0);
                } else if let Some(current) = visual_lines.get(current_visual_line) {
                    // At the end of the last line, keep the column for up/down movement.
                    self.preferred_visual_col = Some(self.cursor_col - current.start_col);
                }
            } else if self.cursor_col > 0 {
                let before = &self.current_line()[..self.cursor_col];
                let last = self.segment_graphemes(before).into_iter().next_back();
                let step = last.map_or(1, |segment| segment.text.len());
                self.set_cursor_col(self.cursor_col - step);
            } else if self.cursor_line > 0 {
                self.cursor_line -= 1;
                let prev_len = self.current_line().len();
                self.set_cursor_col(prev_len);
            }
        }

        // An open menu was computed for the old position; re-query at the new one.
        if self.autocomplete_state.is_some() {
            self.update_autocomplete();
        }
    }

    fn move_to_visual_line(
        &mut self,
        visual_lines: &[VisualLine],
        current_visual_line: usize,
        target_visual_line: usize,
    ) {
        let (Some(current), Some(target)) = (
            visual_lines.get(current_visual_line).copied(),
            visual_lines.get(target_visual_line).copied(),
        ) else {
            return;
        };

        let current_visual_col = match self.snapped_from_cursor_col {
            Some(snapped) => {
                let index = self.find_visual_line_at(visual_lines, current.logical_line, snapped);
                snapped.saturating_sub(visual_lines[index].start_col)
            }
            // The cursor may sit before the visual line only in the not-found fallback; saturating
            // keeps that a column 0 rather than a panic, and the original's negative number is
            // clamped by the target length the same way.
            None => self.cursor_col.saturating_sub(current.start_col),
        };

        let source_is_last = current_visual_line == visual_lines.len() - 1
            || visual_lines
                .get(current_visual_line + 1)
                .is_none_or(|next| next.logical_line != current.logical_line);
        let source_max = if source_is_last {
            current.length
        } else {
            current.length.saturating_sub(1)
        };

        let target_is_last = target_visual_line == visual_lines.len() - 1
            || visual_lines
                .get(target_visual_line + 1)
                .is_none_or(|next| next.logical_line != target.logical_line);
        let target_max = if target_is_last {
            target.length
        } else {
            target.length.saturating_sub(1)
        };

        let move_to_visual_col =
            self.compute_vertical_move_column(current_visual_col, source_max, target_max);

        self.cursor_line = target.logical_line;
        let target_col = target.start_col + move_to_visual_col;
        let logical_len = self.current_line().len();
        self.cursor_col = target_col.min(logical_len);

        // Never leave the cursor inside a multi-grapheme unit such as a paste marker.
        let logical_line = self.lines[target.logical_line].clone();
        for segment in self.segment_graphemes(&logical_line) {
            if segment.index > self.cursor_col {
                break;
            }
            if segment.text.len() <= 1 {
                continue;
            }
            if self.cursor_col < segment.index + segment.text.len() {
                let is_continuation = segment.index < target.start_col;
                let is_moving_down = target_visual_line > current_visual_line;

                if is_continuation && is_moving_down {
                    // The unit began on an earlier visual line and was already visited on the way
                    // down: land on the first visual line past it.
                    let segment_end = segment.index + segment.text.len();
                    let mut next = target_visual_line + 1;
                    while next < visual_lines.len()
                        && visual_lines[next].logical_line == target.logical_line
                        && visual_lines[next].start_col < segment_end
                    {
                        next += 1;
                    }
                    if next < visual_lines.len() {
                        self.move_to_visual_line(visual_lines, current_visual_line, next);
                        return;
                    }
                }

                self.snapped_from_cursor_col = Some(self.cursor_col);
                self.cursor_col = segment.index;
                return;
            }
        }

        self.snapped_from_cursor_col = None;
    }

    /// The sticky-column decision table, ported verbatim from `computeVerticalMoveColumn`.
    fn compute_vertical_move_column(
        &mut self,
        current_visual_col: usize,
        source_max_visual_col: usize,
        target_max_visual_col: usize,
    ) -> usize {
        let has_preferred = self.preferred_visual_col;
        let cursor_in_middle = current_visual_col < source_max_visual_col;
        let target_too_short = target_max_visual_col < current_visual_col;

        let Some(preferred) = has_preferred.filter(|_| !cursor_in_middle) else {
            if target_too_short {
                self.preferred_visual_col = Some(current_visual_col);
                return target_max_visual_col;
            }
            self.preferred_visual_col = None;
            return current_visual_col;
        };

        let target_cant_fit = target_max_visual_col < preferred;
        if target_too_short || target_cant_fit {
            return target_max_visual_col;
        }

        self.preferred_visual_col = None;
        preferred
    }

    fn page_scroll(&mut self, direction: isize) {
        self.last_action = None;
        let page_size = ((self.terminal_rows as f64 * 0.3).floor() as isize).max(5);

        let visual_lines = self.build_visual_line_map(self.last_width.get());
        let current = self.find_current_visual_line(&visual_lines);
        let last = visual_lines.len() as isize - 1;
        let target = (current as isize + direction * page_size).clamp(0, last) as usize;
        self.move_to_visual_line(&visual_lines, current, target);
    }

    fn move_word_backwards(&mut self) {
        self.last_action = None;
        if self.cursor_col == 0 {
            if self.cursor_line > 0 {
                self.cursor_line -= 1;
                let prev_len = self.current_line().len();
                self.set_cursor_col(prev_len);
            }
            return;
        }

        let line = self.current_line().to_string();
        let target = {
            let options = WordNavigationOptions {
                segment: Some(Box::new(|text: &str| self.segment_words(text))),
                is_atomic_segment: Some(Box::new(is_paste_marker)),
            };
            find_word_backward(&line, self.cursor_col, &options)
        };
        self.set_cursor_col(target);
    }

    fn move_word_forwards(&mut self) {
        self.last_action = None;
        let line_len = self.current_line().len();
        if self.cursor_col >= line_len {
            if self.cursor_line < self.lines.len() - 1 {
                self.cursor_line += 1;
                self.set_cursor_col(0);
            }
            return;
        }

        let line = self.current_line().to_string();
        let target = {
            let options = WordNavigationOptions {
                segment: Some(Box::new(|text: &str| self.segment_words(text))),
                is_atomic_segment: Some(Box::new(is_paste_marker)),
            };
            find_word_forward(&line, self.cursor_col, &options)
        };
        self.set_cursor_col(target);
    }

    fn set_cursor_col(&mut self, col: usize) {
        self.cursor_col = col;
        self.preferred_visual_col = None;
        self.snapped_from_cursor_col = None;
    }

    fn move_to_line_start(&mut self) {
        self.last_action = None;
        self.set_cursor_col(0);
    }

    fn move_to_line_end(&mut self) {
        self.last_action = None;
        let len = self.current_line().len();
        self.set_cursor_col(len);
    }

    /// Delete from the cursor to the start of the line, or join with the previous line.
    fn delete_to_start_of_line(&mut self) {
        self.exit_history_browsing();
        let current = self.current_line().to_string();

        if self.cursor_col > 0 {
            self.push_undo_snapshot();
            let deleted = current[..self.cursor_col].to_string();
            self.kill_ring.push(
                &deleted,
                KillDirection::Backward,
                self.last_action == Some(LastAction::Kill),
            );
            self.last_action = Some(LastAction::Kill);
            self.lines[self.cursor_line] = current[self.cursor_col..].to_string();
            self.set_cursor_col(0);
        } else if self.cursor_line > 0 {
            self.push_undo_snapshot();
            self.kill_ring.push(
                "\n",
                KillDirection::Backward,
                self.last_action == Some(LastAction::Kill),
            );
            self.last_action = Some(LastAction::Kill);
            let previous = self.lines[self.cursor_line - 1].clone();
            self.lines[self.cursor_line - 1] = format!("{previous}{current}");
            self.lines.remove(self.cursor_line);
            self.cursor_line -= 1;
            self.set_cursor_col(previous.len());
        }

        self.notify_change();
    }

    /// Delete from the cursor to the end of the line, or join with the next line.
    fn delete_to_end_of_line(&mut self) {
        self.exit_history_browsing();
        let current = self.current_line().to_string();

        if self.cursor_col < current.len() {
            self.push_undo_snapshot();
            let deleted = current[self.cursor_col..].to_string();
            self.kill_ring.push(
                &deleted,
                KillDirection::Forward,
                self.last_action == Some(LastAction::Kill),
            );
            self.last_action = Some(LastAction::Kill);
            self.lines[self.cursor_line] = current[..self.cursor_col].to_string();
        } else if self.cursor_line < self.lines.len() - 1 {
            self.push_undo_snapshot();
            self.kill_ring.push(
                "\n",
                KillDirection::Forward,
                self.last_action == Some(LastAction::Kill),
            );
            self.last_action = Some(LastAction::Kill);
            let next = self.lines[self.cursor_line + 1].clone();
            self.lines[self.cursor_line] = format!("{current}{next}");
            self.lines.remove(self.cursor_line + 1);
        }

        self.notify_change();
    }

    fn delete_word_backwards(&mut self) {
        self.exit_history_browsing();
        let current = self.current_line().to_string();

        if self.cursor_col == 0 {
            if self.cursor_line > 0 {
                self.push_undo_snapshot();
                self.kill_ring.push(
                    "\n",
                    KillDirection::Backward,
                    self.last_action == Some(LastAction::Kill),
                );
                self.last_action = Some(LastAction::Kill);
                let previous = self.lines[self.cursor_line - 1].clone();
                self.lines[self.cursor_line - 1] = format!("{previous}{current}");
                self.lines.remove(self.cursor_line);
                self.cursor_line -= 1;
                self.set_cursor_col(previous.len());
            }
        } else {
            self.push_undo_snapshot();
            let was_kill = self.last_action == Some(LastAction::Kill);
            let old_col = self.cursor_col;
            self.move_word_backwards();
            let delete_from = self.cursor_col;
            self.set_cursor_col(old_col);

            let deleted = current[delete_from..old_col].to_string();
            self.kill_ring
                .push(&deleted, KillDirection::Backward, was_kill);
            self.last_action = Some(LastAction::Kill);

            self.lines[self.cursor_line] =
                format!("{}{}", &current[..delete_from], &current[old_col..]);
            self.set_cursor_col(delete_from);
        }

        self.notify_change();
    }

    fn delete_word_forward(&mut self) {
        self.exit_history_browsing();
        let current = self.current_line().to_string();

        if self.cursor_col >= current.len() {
            if self.cursor_line < self.lines.len() - 1 {
                self.push_undo_snapshot();
                self.kill_ring.push(
                    "\n",
                    KillDirection::Forward,
                    self.last_action == Some(LastAction::Kill),
                );
                self.last_action = Some(LastAction::Kill);
                let next = self.lines[self.cursor_line + 1].clone();
                self.lines[self.cursor_line] = format!("{current}{next}");
                self.lines.remove(self.cursor_line + 1);
            }
        } else {
            self.push_undo_snapshot();
            let was_kill = self.last_action == Some(LastAction::Kill);
            let old_col = self.cursor_col;
            self.move_word_forwards();
            let delete_to = self.cursor_col;
            self.set_cursor_col(old_col);

            let deleted = current[old_col..delete_to].to_string();
            self.kill_ring
                .push(&deleted, KillDirection::Forward, was_kill);
            self.last_action = Some(LastAction::Kill);

            self.lines[self.cursor_line] =
                format!("{}{}", &current[..old_col], &current[delete_to..]);
        }

        self.notify_change();
    }

    fn delete_to_end_forward(&mut self) {
        self.exit_history_browsing();
        self.last_action = None;
        let current = self.current_line().to_string();

        if self.cursor_col < current.len() {
            self.push_undo_snapshot();
            let after_cursor = current[self.cursor_col..].to_string();
            let first = self.segment_graphemes(&after_cursor).into_iter().next();
            let length = first.map_or(1, |segment| segment.text.len());
            let before = &current[..self.cursor_col];
            let after = &current[(self.cursor_col + length).min(current.len())..];
            self.lines[self.cursor_line] = format!("{before}{after}");
        } else if self.cursor_line < self.lines.len() - 1 {
            self.push_undo_snapshot();
            let next = self.lines[self.cursor_line + 1].clone();
            self.lines[self.cursor_line] = format!("{current}{next}");
            self.lines.remove(self.cursor_line + 1);
        }

        self.notify_change();
        self.refresh_autocomplete_after_edit();
    }

    /// Re-query an open menu, or trigger one when the cursor is back in a completable context.
    fn refresh_autocomplete_after_edit(&mut self) {
        if self.autocomplete_state.is_some() {
            self.update_autocomplete();
            return;
        }
        let before = self.current_line()[..self.cursor_col].to_string();
        if self.is_in_slash_command_context(&before) || self.matches_trigger_pattern(&before) {
            self.try_trigger_autocomplete(false);
        }
    }

    fn handle_backspace(&mut self) {
        self.exit_history_browsing();
        self.last_action = None;

        if self.cursor_col > 0 {
            self.push_undo_snapshot();
            let line = self.current_line().to_string();
            let before_cursor = &line[..self.cursor_col];
            let last = self
                .segment_graphemes(before_cursor)
                .into_iter()
                .next_back();
            let grapheme_len = last.as_ref().map_or(1, |segment| segment.text.len());

            if let Some(segment) = &last {
                if let Some(marker) =
                    paste_marker(&segment.text).filter(|_| is_paste_marker(&segment.text))
                {
                    self.remove_paste_marker(marker.id);
                }
            }

            let line = self.current_line().to_string();
            let before = &line[..self.cursor_col - grapheme_len];
            let after = &line[self.cursor_col..];
            self.lines[self.cursor_line] = format!("{before}{after}");
            self.set_cursor_col(self.cursor_col - grapheme_len);
        } else if self.cursor_line > 0 {
            self.push_undo_snapshot();
            let current = self.lines[self.cursor_line].clone();
            let previous = self.lines[self.cursor_line - 1].clone();
            self.lines[self.cursor_line - 1] = format!("{previous}{current}");
            self.lines.remove(self.cursor_line);
            self.cursor_line -= 1;
            self.set_cursor_col(previous.len());
        }

        self.notify_change();
        self.refresh_autocomplete_after_edit();
    }

    /// Drop a paste's content and renumber the markers that followed it.
    fn remove_paste_marker(&mut self, target_id: u32) {
        self.pastes.retain(|(id, _)| *id != target_id);
        self.paste_counter = self.paste_counter.saturating_sub(1);

        let mut higher: Vec<u32> = self
            .pastes
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| *id > target_id)
            .collect();
        higher.sort_unstable();
        for id in higher {
            if let Some(position) = self.pastes.iter().position(|(existing, _)| *existing == id) {
                let (_, value) = self.pastes.remove(position);
                self.pastes.push((id - 1, value));
            }
        }

        for line in &mut self.lines {
            *line = renumber_markers(line, target_id);
        }
    }

    fn handle_paste(&mut self, pasted_text: &str) {
        self.cancel_autocomplete();
        self.exit_history_browsing();
        self.last_action = None;
        self.push_undo_snapshot();

        // tmux with extended-keys-format=csi-u re-encodes control bytes inside a bracketed paste as
        // CSI-u Ctrl+<letter>; decode them back so the newline filter below keeps the newline.
        let decoded = decode_csi_u_controls(pasted_text);
        let clean = normalize_text(&decoded);
        let filtered: String = clean
            .chars()
            .filter(|ch| *ch == '\n' || (*ch as u32) >= 32)
            .collect();

        let mut filtered = filtered;
        if filtered.starts_with(['/', '~', '.']) {
            let before = if self.cursor_col > 0 {
                self.current_line()[..self.cursor_col].chars().next_back()
            } else {
                None
            };
            if before.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
                filtered = format!(" {filtered}");
            }
        }

        let pasted_lines: Vec<&str> = filtered.split('\n').collect();
        let total_chars = filtered.encode_utf16().count();
        if pasted_lines.len() > 10 || total_chars > 1000 {
            self.paste_counter += 1;
            let paste_id = self.paste_counter;
            let marker = if pasted_lines.len() > 10 {
                format!("[paste #{paste_id} +{} lines]", pasted_lines.len())
            } else {
                format!("[paste #{paste_id} {total_chars} chars]")
            };
            self.pastes.push((paste_id, filtered));
            self.insert_text_at_cursor_internal(&marker);
            return;
        }

        self.insert_text_at_cursor_internal(&filtered);
    }

    fn add_new_line(&mut self) {
        self.cancel_autocomplete();
        self.exit_history_browsing();
        self.last_action = None;
        self.push_undo_snapshot();

        let (before, after) = {
            let (before, after) = self.split_at_cursor();
            (before.to_string(), after.to_string())
        };
        self.lines[self.cursor_line] = before;
        self.lines.insert(self.cursor_line + 1, after);
        self.cursor_line += 1;
        self.set_cursor_col(0);
        self.notify_change();
    }

    fn should_submit_on_backslash_enter(&self, data: &str) -> bool {
        if self.disable_submit {
            return false;
        }
        if !key_matches(data, "enter") {
            return false;
        }
        let kb = get_keybindings();
        let submit_keys = kb.get_keys("tui.input.submit");
        let shift_enter = KeyId::parse("shift+enter").expect("valid key id");
        let shift_return = KeyId::parse("shift+return").expect("valid key id");
        if !submit_keys
            .iter()
            .any(|key| *key == shift_enter || *key == shift_return)
        {
            return false;
        }
        self.cursor_col > 0 && self.current_line()[..self.cursor_col].ends_with('\\')
    }

    fn submit_value(&mut self) {
        self.cancel_autocomplete();
        let result = crate::js_string::trim(&self.expand_paste_markers(&self.text())).to_string();

        self.lines = vec![String::new()];
        self.cursor_line = 0;
        self.cursor_col = 0;
        self.pastes.clear();
        self.paste_counter = 0;
        self.exit_history_browsing();
        self.scroll_offset.set(0);
        self.undo_stack.clear();
        self.last_action = None;

        self.notify_change();
        if let Some(on_submit) = self.on_submit.as_mut() {
            on_submit(&result);
        }
    }

    fn insert_character(&mut self, character: &str, skip_undo_coalescing: bool) {
        self.exit_history_browsing();

        if !skip_undo_coalescing {
            if is_whitespace_segment(character) || self.last_action != Some(LastAction::TypeWord) {
                self.push_undo_snapshot();
            }
            self.last_action = Some(LastAction::TypeWord);
        }

        let (before, after) = {
            let (before, after) = self.split_at_cursor();
            (before.to_string(), after.to_string())
        };
        self.lines[self.cursor_line] = format!("{before}{character}{after}");
        self.set_cursor_col(self.cursor_col + character.len());
        self.notify_change();

        if self.autocomplete_state.is_some() {
            self.update_autocomplete();
            return;
        }

        let before = self.current_line()[..self.cursor_col].to_string();
        let single = {
            let mut chars = character.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => Some(ch),
                _ => None,
            }
        };
        let starts_slash_command = single == Some('/') && self.is_at_start_of_message();
        let starts_symbol = single
            .is_some_and(|ch| self.autocomplete_trigger_characters.contains(&ch))
            && self.matches_trigger_pattern(&before);
        let continues_word = is_word_typing_segment(character)
            && (self.is_in_slash_command_context(&before) || self.matches_trigger_pattern(&before));
        if starts_slash_command || starts_symbol || continues_word {
            self.try_trigger_autocomplete(false);
        }
    }

    fn insert_text_at_cursor_internal(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let normalized = normalize_text(text);
        let inserted: Vec<&str> = normalized.split('\n').collect();
        let (before, after) = {
            let (before, after) = self.split_at_cursor();
            (before.to_string(), after.to_string())
        };

        if inserted.len() == 1 {
            self.lines[self.cursor_line] = format!("{before}{normalized}{after}");
            self.set_cursor_col(self.cursor_col + normalized.len());
        } else {
            let tail: Vec<String> = self.lines[self.cursor_line + 1..].to_vec();
            let head: Vec<String> = self.lines[..self.cursor_line].to_vec();
            let mut lines = head;
            lines.push(format!("{before}{}", inserted[0]));
            lines.extend(
                inserted[1..inserted.len() - 1]
                    .iter()
                    .map(|line| line.to_string()),
            );
            let last = inserted[inserted.len() - 1];
            lines.push(format!("{last}{after}"));
            lines.extend(tail);
            self.lines = lines;
            self.cursor_line += inserted.len() - 1;
            self.set_cursor_col(last.len());
        }

        self.notify_change();
    }

    fn yank(&mut self) {
        if self.kill_ring.is_empty() {
            return;
        }
        self.push_undo_snapshot();
        let text = self.kill_ring.peek().unwrap_or_default().to_string();
        self.insert_yanked_text(&text);
        self.last_action = Some(LastAction::Yank);
    }

    fn yank_pop(&mut self) {
        if self.last_action != Some(LastAction::Yank) || self.kill_ring.len() <= 1 {
            return;
        }
        self.push_undo_snapshot();
        self.delete_yanked_text();
        self.kill_ring.rotate();
        let text = self.kill_ring.peek().unwrap_or_default().to_string();
        self.insert_yanked_text(&text);
        self.last_action = Some(LastAction::Yank);
    }

    fn insert_yanked_text(&mut self, text: &str) {
        self.exit_history_browsing();
        let yanked: Vec<&str> = text.split('\n').collect();

        if yanked.len() == 1 {
            let (before, after) = {
                let (before, after) = self.split_at_cursor();
                (before.to_string(), after.to_string())
            };
            self.lines[self.cursor_line] = format!("{before}{text}{after}");
            self.set_cursor_col(self.cursor_col + text.len());
        } else {
            let (before, after) = {
                let (before, after) = self.split_at_cursor();
                (before.to_string(), after.to_string())
            };
            self.lines[self.cursor_line] = format!("{before}{}", yanked[0]);
            for (index, line) in yanked.iter().enumerate().take(yanked.len() - 1).skip(1) {
                self.lines
                    .insert(self.cursor_line + index, (*line).to_string());
            }
            let last_line_index = self.cursor_line + yanked.len() - 1;
            let last = yanked[yanked.len() - 1];
            self.lines.insert(last_line_index, format!("{last}{after}"));
            self.cursor_line = last_line_index;
            self.set_cursor_col(last.len());
        }

        self.notify_change();
    }

    fn delete_yanked_text(&mut self) {
        let Some(yanked) = self.kill_ring.peek().map(str::to_string) else {
            return;
        };
        let yank_lines: Vec<&str> = yanked.split('\n').collect();

        if yank_lines.len() == 1 {
            let line = self.current_line().to_string();
            let delete_len = yanked.len();
            let before = &line[..self.cursor_col.saturating_sub(delete_len)];
            let after = &line[self.cursor_col..];
            self.lines[self.cursor_line] = format!("{before}{after}");
            self.set_cursor_col(self.cursor_col.saturating_sub(delete_len));
        } else {
            let start_line = self.cursor_line - (yank_lines.len() - 1);
            let start_col = self.lines[start_line].len() - yank_lines[0].len();
            let after_cursor = self.lines[self.cursor_line][self.cursor_col..].to_string();
            let before_yank = self.lines[start_line][..start_col].to_string();
            let merged = format!("{before_yank}{after_cursor}");
            self.lines
                .splice(start_line..start_line + yank_lines.len(), [merged]);
            self.cursor_line = start_line;
            self.set_cursor_col(start_col);
        }

        self.notify_change();
    }

    fn push_undo_snapshot(&mut self) {
        self.undo_stack.push(&EditorSnapshot {
            lines: self.lines.clone(),
            cursor_line: self.cursor_line,
            cursor_col: self.cursor_col,
            pastes: self.pastes.clone(),
            paste_counter: self.paste_counter,
        });
    }

    fn undo(&mut self) {
        self.exit_history_browsing();
        let Some(snapshot) = self.undo_stack.pop() else {
            return;
        };
        self.lines = snapshot.lines;
        self.cursor_line = snapshot.cursor_line;
        self.cursor_col = snapshot.cursor_col;
        self.pastes = snapshot.pastes;
        self.paste_counter = snapshot.paste_counter;
        self.last_action = None;
        self.preferred_visual_col = None;
        self.notify_change();
    }

    fn jump_to_char(&mut self, needle: &str, direction: JumpDirection) {
        self.last_action = None;
        let forward = direction == JumpDirection::Forward;
        let mut line_index = self.cursor_line as isize;

        loop {
            if forward {
                if line_index as usize >= self.lines.len() {
                    break;
                }
            } else if line_index < 0 {
                break;
            }
            let line = &self.lines[line_index as usize];
            let is_current = line_index as usize == self.cursor_line;
            let found = if forward {
                let from = if is_current {
                    next_char_boundary(line, self.cursor_col)
                } else {
                    Some(0)
                };
                from.and_then(|from| line[from..].find(needle).map(|offset| from + offset))
            } else {
                let limit = if is_current {
                    previous_char_boundary(line, self.cursor_col)
                } else {
                    Some(line.len())
                };
                match limit {
                    Some(limit) => last_match_at_or_before(line, needle, limit),
                    None => None,
                }
            };

            if let Some(index) = found {
                self.cursor_line = line_index as usize;
                self.set_cursor_col(index);
                return;
            }
            line_index += if forward { 1 } else { -1 };
        }
    }

    /// Apply the currently selected suggestion and close the menu.
    fn apply_selected_completion(&mut self) -> bool {
        let Some(item) = self
            .autocomplete_list
            .as_ref()
            .and_then(|list| list.selected_item().cloned())
        else {
            return false;
        };
        if self.autocomplete_state.is_none() || self.autocomplete_provider.is_none() {
            return false;
        }

        self.push_undo_snapshot();
        self.last_action = None;
        let prefix = self.autocomplete_prefix.clone();
        // The dropdown and the provider describe an item the same way; the original passes its
        // `SelectItem` straight through, so the port converts shape, not contents.
        let item = AutocompleteItem {
            value: item.value,
            label: item.label,
            description: item.description,
        };
        let Some(result) = self.autocomplete_provider.as_ref().map(|provider| {
            provider.apply_completion(
                &self.lines,
                self.cursor_line,
                self.cursor_col,
                &item,
                &prefix,
            )
        }) else {
            return false;
        };
        self.lines = result.lines;
        self.cursor_line = result.cursor_line;
        self.set_cursor_col(result.cursor_col);
        self.cancel_autocomplete();
        true
    }

    /// Enter inside the menu: insert, apply, or ask the caller to submit.
    pub fn confirm_autocomplete(&mut self) -> ConfirmResult {
        let before = self.current_line()[..self.cursor_col].to_string();
        let submits_command = self.autocomplete_prefix.starts_with('/')
            && self.is_in_slash_command_name_context(&before);
        if !self.apply_selected_completion() {
            return ConfirmResult::None;
        }
        if submits_command {
            return ConfirmResult::Submit;
        }
        self.notify_change();
        ConfirmResult::Applied
    }

    // Autocomplete context helpers

    fn is_slash_menu_allowed(&self) -> bool {
        self.cursor_line == 0
    }

    fn is_at_start_of_message(&self) -> bool {
        if !self.is_slash_menu_allowed() {
            return false;
        }
        let before = &self.current_line()[..self.cursor_col];
        let trimmed = crate::js_string::trim(before);
        trimmed.is_empty() || trimmed == "/"
    }

    fn is_in_slash_command_context(&self, text_before_cursor: &str) -> bool {
        self.is_slash_menu_allowed() && trim_start(text_before_cursor).starts_with('/')
    }

    fn is_in_slash_command_name_context(&self, text_before_cursor: &str) -> bool {
        self.is_in_slash_command_context(text_before_cursor)
            && !trim_start(text_before_cursor).contains(' ')
    }

    /// Whether a completion token ends at the end of `text`: `(?:^|sep)[wrappers]*(?:@"[^"]*|trigger
    /// <non-separator run>)`.
    fn matches_trigger_pattern(&self, text: &str) -> bool {
        let mut candidates = vec![0usize];
        for (index, ch) in text.char_indices() {
            if is_autocomplete_separator(ch) {
                candidates.push(index + ch.len_utf8());
            }
        }

        for start in candidates {
            if start > text.len() {
                continue;
            }
            let mut position = start;
            while let Some(ch) = text[position..].chars().next() {
                if is_token_wrapper(ch) {
                    position += ch.len_utf8();
                } else {
                    break;
                }
            }
            let rest = &text[position..];
            if let Some(quoted) = rest.strip_prefix("@\"") {
                if !quoted.contains('"') {
                    return true;
                }
            }
            let Some(first) = rest.chars().next() else {
                continue;
            };
            if !self.autocomplete_trigger_characters.contains(&first) {
                continue;
            }
            let after = &rest[first.len_utf8()..];
            if !after.chars().any(is_autocomplete_separator) {
                return true;
            }
        }
        false
    }

    fn set_autocomplete_trigger_characters(&mut self, characters: &[char]) {
        let mut next = DEFAULT_AUTOCOMPLETE_TRIGGER_CHARACTERS.to_vec();
        for character in characters {
            if character.len_utf16() != 1
                || *character == '/'
                || is_whitespace_char(*character)
                || next.contains(character)
            {
                continue;
            }
            next.push(*character);
        }
        self.autocomplete_trigger_characters = next;
    }

    fn get_best_autocomplete_match_index(
        items: &[AutocompleteItem],
        prefix: &str,
    ) -> Option<usize> {
        if prefix.is_empty() {
            return None;
        }
        let mut first_prefix = None;
        for (index, item) in items.iter().enumerate() {
            if item.value == prefix {
                return Some(index);
            }
            if first_prefix.is_none() && item.value.starts_with(prefix) {
                first_prefix = Some(index);
            }
        }
        first_prefix
    }

    fn create_autocomplete_list(&self, prefix: &str, items: Vec<SelectItem>) -> SelectList {
        let layout = if prefix.starts_with('/') {
            SelectListLayoutOptions {
                min_primary_column_width: Some(SLASH_COMMAND_MIN_PRIMARY_COLUMN_WIDTH),
                max_primary_column_width: Some(SLASH_COMMAND_MAX_PRIMARY_COLUMN_WIDTH),
                truncate_primary: None,
            }
        } else {
            SelectListLayoutOptions::default()
        };
        SelectList::new(
            items,
            self.autocomplete_max_visible,
            self.theme.select_list.clone(),
            layout,
        )
    }

    fn try_trigger_autocomplete(&mut self, explicit_tab: bool) {
        self.request_autocomplete(false, explicit_tab);
    }

    fn handle_tab_completion(&mut self) {
        if self.autocomplete_provider.is_none() {
            return;
        }
        let before = self.current_line()[..self.cursor_col].to_string();
        if self.is_in_slash_command_name_context(&before) {
            self.request_autocomplete(false, true);
        } else {
            self.request_autocomplete(true, true);
        }
    }

    fn request_autocomplete(&mut self, force: bool, explicit_tab: bool) {
        let suggestions = {
            let Some(provider) = self.autocomplete_provider.as_ref() else {
                return;
            };
            if force
                && !provider.should_trigger_file_completion(
                    &self.lines,
                    self.cursor_line,
                    self.cursor_col,
                )
            {
                return;
            }
            provider.get_suggestions(&self.lines, self.cursor_line, self.cursor_col, force)
        };

        let Some(suggestions) = suggestions.filter(|suggestions| !suggestions.items.is_empty())
        else {
            self.cancel_autocomplete();
            self.request_render();
            return;
        };

        if force && explicit_tab && suggestions.items.len() == 1 {
            let item = suggestions.items[0].clone();
            self.push_undo_snapshot();
            self.last_action = None;
            let result = self
                .autocomplete_provider
                .as_ref()
                .map(|provider| {
                    provider.apply_completion(
                        &self.lines,
                        self.cursor_line,
                        self.cursor_col,
                        &item,
                        &suggestions.prefix,
                    )
                })
                .unwrap_or_else(|| CompletionResult {
                    lines: self.lines.clone(),
                    cursor_line: self.cursor_line,
                    cursor_col: self.cursor_col,
                });
            self.lines = result.lines;
            self.cursor_line = result.cursor_line;
            self.set_cursor_col(result.cursor_col);
            self.notify_change();
            self.request_render();
            return;
        }

        let mode = if force {
            AutocompleteMode::Force
        } else {
            AutocompleteMode::Regular
        };
        self.apply_autocomplete_suggestions(&suggestions, mode);
        self.request_render();
    }

    fn apply_autocomplete_suggestions(
        &mut self,
        suggestions: &AutocompleteSuggestions,
        state: AutocompleteMode,
    ) {
        self.autocomplete_prefix = suggestions.prefix.clone();
        let items: Vec<SelectItem> = suggestions
            .items
            .iter()
            .map(|item| SelectItem {
                value: item.value.clone(),
                label: item.label.clone(),
                description: item.description.clone(),
            })
            .collect();
        let mut list = self.create_autocomplete_list(&suggestions.prefix, items);
        if let Some(index) =
            Self::get_best_autocomplete_match_index(&suggestions.items, &suggestions.prefix)
        {
            list.set_selected_index(index);
        }
        self.autocomplete_list = Some(list);
        self.autocomplete_state = Some(state);
    }

    fn cancel_autocomplete(&mut self) {
        self.autocomplete_state = None;
        self.autocomplete_list = None;
        self.autocomplete_prefix.clear();
    }

    fn update_autocomplete(&mut self) {
        if self.autocomplete_state.is_none() || self.autocomplete_provider.is_none() {
            return;
        }
        let force = self.autocomplete_state == Some(AutocompleteMode::Force);
        self.request_autocomplete(force, false);
    }

    fn expand_paste_markers(&self, text: &str) -> String {
        let mut result = text.to_string();
        for (paste_id, content) in &self.pastes {
            result = replace_markers_with_id(&result, *paste_id, content);
        }
        result
    }

    /// Process one chunk of terminal input.
    pub fn process_input(&mut self, data: &str) {
        let kb = get_keybindings();

        if let Some(mode) = self.jump_mode {
            if kb.matches(data, "tui.editor.jumpForward")
                || kb.matches(data, "tui.editor.jumpBackward")
            {
                self.jump_mode = None;
                return;
            }
            let printable = decode_printable_key(data).or_else(|| {
                let mut chars = data.chars();
                match chars.next() {
                    Some(ch) if (ch as u32) >= 32 => Some(data.to_string()),
                    _ => None,
                }
            });
            if let Some(printable) = printable {
                self.jump_mode = None;
                self.jump_to_char(&printable, mode);
                return;
            }
            self.jump_mode = None;
        }

        let mut data = data.to_string();
        if data.contains("\x1b[200~") {
            self.is_in_paste = true;
            self.paste_buffer.clear();
            data = data.replacen("\x1b[200~", "", 1);
        }

        if self.is_in_paste {
            self.paste_buffer.push_str(&data);
            if let Some(end_index) = self.paste_buffer.find("\x1b[201~") {
                let paste_content = self.paste_buffer[..end_index].to_string();
                if !paste_content.is_empty() {
                    self.handle_paste(&paste_content);
                }
                self.is_in_paste = false;
                let remaining = self.paste_buffer[end_index + 6..].to_string();
                self.paste_buffer.clear();
                if !remaining.is_empty() {
                    self.process_input(&remaining);
                }
            }
            return;
        }

        if kb.matches(&data, "tui.input.copy") {
            return;
        }
        if kb.matches(&data, "tui.editor.undo") {
            self.undo();
            return;
        }

        if self.autocomplete_state.is_some() && self.autocomplete_list.is_some() {
            if kb.matches(&data, "tui.select.cancel") {
                self.cancel_autocomplete();
                return;
            }
            if kb.matches(&data, "tui.select.up")
                || kb.matches(&data, "tui.select.down")
                || kb.matches(&data, "tui.select.pageUp")
                || kb.matches(&data, "tui.select.pageDown")
            {
                if let Some(list) = self.autocomplete_list.as_mut() {
                    list.handle_input(&data);
                }
                return;
            }
            if kb.matches(&data, "tui.input.tab") {
                if self.apply_selected_completion() {
                    self.notify_change();
                }
                return;
            }
            if kb.matches(&data, "tui.select.confirm")
                && self.confirm_autocomplete() == ConfirmResult::Applied
            {
                return;
            }
        }

        if kb.matches(&data, "tui.input.tab") && self.autocomplete_state.is_none() {
            self.handle_tab_completion();
            return;
        }

        if kb.matches(&data, "tui.editor.deleteToLineEnd") {
            self.delete_to_end_of_line();
            return;
        }
        if kb.matches(&data, "tui.editor.deleteToLineStart") {
            self.delete_to_start_of_line();
            return;
        }
        if kb.matches(&data, "tui.editor.deleteWordBackward") {
            self.delete_word_backwards();
            return;
        }
        if kb.matches(&data, "tui.editor.deleteWordForward") {
            self.delete_word_forward();
            return;
        }
        if kb.matches(&data, "tui.editor.deleteCharBackward")
            || key_matches(&data, "shift+backspace")
        {
            self.handle_backspace();
            return;
        }
        if kb.matches(&data, "tui.editor.deleteCharForward") || key_matches(&data, "shift+delete") {
            self.delete_to_end_forward();
            return;
        }

        if kb.matches(&data, "tui.editor.yank") {
            self.yank();
            return;
        }
        if kb.matches(&data, "tui.editor.yankPop") {
            self.yank_pop();
            return;
        }

        if kb.matches(&data, "tui.editor.historyPrevious") {
            self.cancel_autocomplete();
            self.navigate_history(-1);
            return;
        }
        if kb.matches(&data, "tui.editor.historyNext") {
            self.cancel_autocomplete();
            self.navigate_history(1);
            return;
        }

        if kb.matches(&data, "tui.editor.cursorLineStart") {
            self.move_to_line_start();
            return;
        }
        if kb.matches(&data, "tui.editor.cursorLineEnd") {
            self.move_to_line_end();
            return;
        }
        if kb.matches(&data, "tui.editor.cursorWordLeft") {
            self.move_word_backwards();
            return;
        }
        if kb.matches(&data, "tui.editor.cursorWordRight") {
            self.move_word_forwards();
            return;
        }

        let is_newline = kb.matches(&data, "tui.input.newLine")
            || (data.starts_with('\n') && data.len() > 1)
            || data == "\x1b\r"
            || data == "\x1b[13;2~"
            || (data.len() > 1 && data.contains('\x1b') && data.contains('\r'))
            || data == "\n";
        if is_newline {
            if self.should_submit_on_backslash_enter(&data) {
                self.handle_backspace();
                self.submit_value();
                return;
            }
            self.add_new_line();
            return;
        }

        if kb.matches(&data, "tui.input.submit") {
            if self.disable_submit {
                return;
            }
            if self.cursor_col > 0 && self.current_line()[..self.cursor_col].ends_with('\\') {
                self.handle_backspace();
                self.add_new_line();
                return;
            }
            self.submit_value();
            return;
        }

        if kb.matches(&data, "tui.editor.cursorUp") {
            let first = self.is_on_first_visual_line();
            if first && (self.is_editor_empty() || self.history_index > -1 || self.cursor_col == 0)
            {
                self.navigate_history(-1);
            } else if first {
                self.move_to_line_start();
            } else {
                self.move_cursor(-1, 0);
            }
            return;
        }
        if kb.matches(&data, "tui.editor.cursorDown") {
            let last = self.is_on_last_visual_line();
            if self.history_index > -1 && last {
                self.navigate_history(1);
            } else if last {
                self.move_to_line_end();
            } else {
                self.move_cursor(1, 0);
            }
            return;
        }
        if kb.matches(&data, "tui.editor.cursorRight") {
            self.move_cursor(0, 1);
            return;
        }
        if kb.matches(&data, "tui.editor.cursorLeft") {
            self.move_cursor(0, -1);
            return;
        }

        if kb.matches(&data, "tui.editor.pageUp") {
            self.page_scroll(-1);
            return;
        }
        if kb.matches(&data, "tui.editor.pageDown") {
            self.page_scroll(1);
            return;
        }

        if kb.matches(&data, "tui.editor.jumpForward") {
            self.jump_mode = Some(JumpDirection::Forward);
            return;
        }
        if kb.matches(&data, "tui.editor.jumpBackward") {
            self.jump_mode = Some(JumpDirection::Backward);
            return;
        }

        if key_matches(&data, "shift+space") {
            self.insert_character(" ", false);
            return;
        }

        if let Some(printable) = decode_printable_key(&data) {
            self.insert_character(&printable, false);
            return;
        }

        if data.chars().next().is_some_and(|ch| (ch as u32) >= 32) {
            self.insert_character(&data, false);
        }
    }
}

impl Component for Editor {
    fn render(&self, width: usize) -> Vec<String> {
        let max_padding = width.saturating_sub(1) / 2;
        let padding_x = self.padding_x.min(max_padding);
        let content_width = (width.saturating_sub(padding_x * 2)).max(1);

        // With padding the cursor may overflow into it; without padding one column is reserved.
        let layout_width = (content_width - usize::from(padding_x == 0)).max(1);
        self.last_width.set(layout_width);

        let layout_lines = self.layout_text(layout_width);

        let max_visible_lines = ((self.terminal_rows as f64 * 0.3).floor() as usize).max(5);
        let cursor_line_index = layout_lines
            .iter()
            .position(|line| line.has_cursor)
            .unwrap_or(0);

        let mut scroll_offset = self.scroll_offset.get();
        if cursor_line_index < scroll_offset {
            scroll_offset = cursor_line_index;
        } else if cursor_line_index >= scroll_offset + max_visible_lines {
            scroll_offset = cursor_line_index + 1 - max_visible_lines;
        }
        let max_scroll_offset = layout_lines.len().saturating_sub(max_visible_lines);
        scroll_offset = scroll_offset.min(max_scroll_offset);
        self.scroll_offset.set(scroll_offset);

        let visible_end = (scroll_offset + max_visible_lines).min(layout_lines.len());
        let visible_lines = &layout_lines[scroll_offset..visible_end];
        self.rendered_visible_line_count.set(visible_lines.len());

        let left_padding = " ".repeat(padding_x);
        let right_padding = left_padding.clone();
        let mut result = Vec::with_capacity(visible_lines.len() + 2);
        result.push(self.render_top_border(width, scroll_offset));

        let emit_cursor_marker = self.focused;
        for layout_line in visible_lines {
            let mut display_text = layout_line.text.clone();
            let mut line_visible_width = visible_width(&layout_line.text);
            let mut cursor_in_padding = false;

            if let (true, Some(cursor_pos)) = (layout_line.has_cursor, layout_line.cursor_pos) {
                let before = &layout_line.text[..cursor_pos];
                let after = &layout_line.text[cursor_pos..];
                let marker = if emit_cursor_marker {
                    CURSOR_MARKER
                } else {
                    ""
                };

                if after.is_empty() {
                    display_text = format!("{before}{marker}{}", render_fake_cursor(" "));
                    line_visible_width += 1;
                    if line_visible_width > content_width && padding_x > 0 {
                        cursor_in_padding = true;
                    }
                } else {
                    let first = self
                        .segment_graphemes(after)
                        .into_iter()
                        .next()
                        .map_or(String::new(), |segment| segment.text);
                    let rest_after = &after[first.len()..];
                    display_text =
                        format!("{before}{marker}{}{rest_after}", render_fake_cursor(&first));
                }
            }

            let padding = " ".repeat(content_width.saturating_sub(line_visible_width));
            let line_right_padding = if cursor_in_padding {
                right_padding.get(1..).unwrap_or("")
            } else {
                &right_padding
            };
            result.push(format!(
                "{left_padding}{display_text}{padding}{line_right_padding}"
            ));
        }

        let lines_below = layout_lines.len() - (scroll_offset + visible_lines.len());
        result.push(self.render_bottom_border(width, lines_below));

        self.rendered_autocomplete_height.set(0);
        if self.autocomplete_state.is_some() {
            if let Some(list) = &self.autocomplete_list {
                let autocomplete_lines = list.render(content_width);
                self.rendered_autocomplete_height
                    .set(autocomplete_lines.len());
                for line in autocomplete_lines {
                    let line_width = visible_width(&line);
                    let padding = " ".repeat(content_width.saturating_sub(line_width));
                    result.push(format!("{left_padding}{line}{padding}{right_padding}"));
                }
            }
        }

        result
    }

    fn handle_input(&mut self, data: &str) {
        self.process_input(data);
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        let autocomplete_start_row = self.rendered_visible_line_count.get() as isize + 2;
        if self.autocomplete_state.is_some()
            && self.autocomplete_list.is_some()
            && event.y >= autocomplete_start_row
            && event.y < autocomplete_start_row + self.rendered_autocomplete_height.get() as isize
        {
            let max_padding = event.width.saturating_sub(1) / 2;
            let padding_x = self.padding_x.min(max_padding);
            let content_width = (event.width.saturating_sub(padding_x * 2)).max(1);
            let local = MouseEvent {
                x: event.x - padding_x as isize,
                y: event.y - autocomplete_start_row,
                width: content_width,
                height: self.rendered_autocomplete_height.get(),
                ..event
            };
            let result = self
                .autocomplete_list
                .as_mut()
                .map(|list| list.handle_mouse(local))
                .unwrap_or_else(MouseResult::ignored);
            if result.handled
                && event.kind == MouseEventType::Click
                && self.apply_selected_completion()
            {
                self.notify_change();
            }
            // The original wraps the list's answer as `{ ...result, focus: true }`: a click in the
            // dropdown focuses the editor that hosts it.
            return if result.handled {
                MouseResult {
                    focus: true,
                    ..result
                }
            } else {
                MouseResult::ignored()
            };
        }

        // Press/drag/release stay unhandled so the renderer's text selection can run over the rows;
        // the renderer synthesizes the click that positions the cursor.
        if event.kind != MouseEventType::Click || event.button != MouseButton::Left {
            return MouseResult::ignored();
        }
        if event.y <= 0 || event.y > self.rendered_visible_line_count.get() as isize {
            return MouseResult::handled_with_focus();
        }

        let visual_lines = self.build_visual_line_map(self.last_width.get());
        let visual_index = (self.scroll_offset.get() as isize + event.y - 1) as usize;
        let Some(visual) = visual_lines.get(visual_index).copied() else {
            return MouseResult::handled_with_focus();
        };

        let logical_line = self.lines[visual.logical_line].clone();
        let chunk_end = visual.start_col + visual.length;
        let chunk = &logical_line[visual.start_col..chunk_end];
        let max_padding = event.width.saturating_sub(1) / 2;
        let padding_x = self.padding_x.min(max_padding);
        let target_column = (event.x - padding_x as isize).max(0) as usize;

        let mut visible_column = 0usize;
        let mut target_index = chunk.len();
        let mut last_grapheme_index = 0usize;
        for segment in self.segment_graphemes(chunk) {
            let next_column = visible_column + visible_width(&segment.text);
            last_grapheme_index = segment.index;
            if target_column < next_column {
                target_index = segment.index;
                break;
            }
            visible_column = next_column;
        }

        let is_last_segment = visual_index == visual_lines.len() - 1
            || visual_lines
                .get(visual_index + 1)
                .is_none_or(|next| next.logical_line != visual.logical_line);
        if !is_last_segment && target_index == chunk.len() && !chunk.is_empty() {
            target_index = last_grapheme_index;
        }

        self.cursor_line = visual.logical_line;
        self.set_cursor_col(visual.start_col + target_index);
        self.last_action = None;
        self.exit_history_browsing();
        if self.autocomplete_state.is_some() {
            self.update_autocomplete();
        }
        MouseResult::handled_with_focus()
    }

    fn captures_viewport_input(&self) -> bool {
        self.autocomplete_state.is_some()
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl crate::components::editor_component::EditorComponent for Editor {
    fn get_text(&self) -> String {
        self.text()
    }

    fn set_text(&mut self, text: &str) {
        Editor::set_text(self, text);
    }

    fn set_on_submit(&mut self, callback: Box<dyn FnMut(&str)>) {
        self.on_submit = Some(callback);
    }

    fn set_on_change(&mut self, callback: Box<dyn FnMut(&str)>) {
        self.on_change = Some(callback);
    }

    fn add_to_history(&mut self, text: &str) {
        Editor::add_to_history(self, text);
    }

    fn insert_text_at_cursor(&mut self, text: &str) {
        Editor::insert_text_at_cursor(self, text);
    }

    fn get_expanded_text(&self) -> String {
        self.expanded_text()
    }

    fn set_border_color(&mut self, color: Option<Rc<dyn Fn(&str) -> String>>) {
        Editor::set_border_color(self, color);
    }

    fn set_padding_x(&mut self, padding: usize) {
        Editor::set_padding_x(self, padding);
    }

    fn set_autocomplete_max_visible(&mut self, max_visible: usize) {
        Editor::set_autocomplete_max_visible(self, max_visible);
    }
}

/// `matchesKey(data, id)` for one of the literals the original does not put in the binding table.
fn key_matches(data: &str, id: &str) -> bool {
    KeyId::parse(id).is_some_and(|key| matches_key(data, &key))
}

/// Normalize line endings to `\n` and expand tabs to four spaces.
fn normalize_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ")
}

/// Decode `ESC [ <cp> ; 5 u` control sequences back to their literal byte.
fn decode_csi_u_controls(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'[') {
            let digits_start = index + 2;
            let mut digits_end = digits_start;
            while bytes.get(digits_end).is_some_and(u8::is_ascii_digit) {
                digits_end += 1;
            }
            if digits_end > digits_start && text[digits_end..].starts_with(";5u") {
                let code = text[digits_start..digits_end].parse::<u32>().unwrap_or(0);
                let replacement = if (97..=122).contains(&code) {
                    Some((code - 96) as u8)
                } else if (65..=90).contains(&code) {
                    Some((code - 64) as u8)
                } else {
                    None
                };
                if let Some(byte) = replacement {
                    result.push(byte as char);
                    index = digits_end + 3;
                    continue;
                }
            }
        }
        let ch = text[index..]
            .chars()
            .next()
            .expect("index on a char boundary");
        result.push(ch);
        index += ch.len_utf8();
    }
    result
}

/// Replace every marker with `paste_id` by `content`.
fn replace_markers_with_id(text: &str, paste_id: u32, content: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let Some(offset) = text[index..].find("[paste #") else {
            result.push_str(&text[index..]);
            break;
        };
        let start = index + offset;
        result.push_str(&text[index..start]);
        match paste_marker(&text[start..]) {
            Some(marker) if marker.id == paste_id => {
                result.push_str(content);
                index = start + marker.len;
            }
            Some(marker) => {
                result.push_str(&text[start..start + marker.len]);
                index = start + marker.len;
            }
            None => {
                result.push_str("[paste #");
                index = start + "[paste #".len();
            }
        }
    }
    result
}

/// Renumber every marker with an id greater than `removed_id` down by one.
fn renumber_markers(line: &str, removed_id: u32) -> String {
    let mut result = String::with_capacity(line.len());
    let mut index = 0;
    while index < line.len() {
        let Some(offset) = line[index..].find("[paste #") else {
            result.push_str(&line[index..]);
            break;
        };
        let start = index + offset;
        result.push_str(&line[index..start]);
        match paste_marker(&line[start..]) {
            Some(marker) if marker.id > removed_id => {
                result.push_str(&format!("[paste #{}{}]", marker.id - 1, marker.suffix));
                index = start + marker.len;
            }
            Some(marker) => {
                result.push_str(&line[start..start + marker.len]);
                index = start + marker.len;
            }
            None => {
                result.push_str("[paste #");
                index = start + "[paste #".len();
            }
        }
    }
    result
}

/// The byte offset of the character after the one at `col`, as `indexOf(needle, col + 1)` behaves.
fn next_char_boundary(text: &str, col: usize) -> Option<usize> {
    text[col..]
        .char_indices()
        .nth(1)
        .map(|(offset, _)| col + offset)
}

/// The byte offset of the character before `col`, clamped to 0 as `lastIndexOf`'s `fromIndex` is.
fn previous_char_boundary(text: &str, col: usize) -> Option<usize> {
    if col == 0 {
        return Some(0);
    }
    text[..col]
        .char_indices()
        .next_back()
        .map(|(offset, _)| offset)
}

/// The last occurrence of `needle` starting at or before `limit`.
fn last_match_at_or_before(text: &str, needle: &str, limit: usize) -> Option<usize> {
    text.match_indices(needle)
        .map(|(index, _)| index)
        .take_while(|index| *index <= limit)
        .last()
}

/// The border row that reports how many lines are hidden in one direction.
fn create_scroll_border(direction: char, hidden_line_count: usize, width: usize) -> String {
    let label = format!(" {direction} {hidden_line_count} more ");
    let label_width = visible_width(&label);
    if label_width + 2 <= width {
        let left_width = (width - label_width) / 2;
        return format!(
            "{}{label}{}",
            "─".repeat(left_width),
            "─".repeat(width - left_width - label_width)
        );
    }

    let indicator = format!("─── {direction} {hidden_line_count} more ");
    let indicator_width = visible_width(&indicator);
    if indicator_width <= width {
        return format!("{indicator}{}", "─".repeat(width - indicator_width));
    }

    let ellipsis: String = "...".chars().take(width).collect();
    let indicator_width = width - visible_width(&ellipsis);
    format!(
        "{}{ellipsis}",
        slice_by_column(&indicator, 0, indicator_width, true)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor() -> Editor {
        Editor::new(EditorTheme::default(), EditorOptions::default())
    }

    fn type_text(editor: &mut Editor, text: &str) {
        for character in text.chars() {
            editor.handle_input(&character.to_string());
        }
    }

    fn large_paste(prefix: &str) -> String {
        let body: Vec<String> = (0..12).map(|index| format!("{prefix}{index}")).collect();
        format!("\x1b[200~{}\x1b[201~", body.join("\n"))
    }

    #[test]
    fn word_wrap_breaks_at_spaces_and_keeps_trailing_space() {
        let chunks = word_wrap_line("aaa bbb ccc", 8, None);
        let texts: Vec<&str> = chunks.iter().map(|chunk| chunk.text.as_str()).collect();
        // The break lands before "ccc", so the first row keeps both words and the space run.
        assert_eq!(texts, ["aaa bbb ", "ccc"]);
        assert_eq!(chunks[0].start, 0);
        assert_eq!(chunks[1].start, 8);
        assert_eq!(chunks[1].end, 11);
    }

    #[test]
    fn word_wrap_force_breaks_a_word_longer_than_the_line() {
        let chunks = word_wrap_line("abcdefgh", 3, None);
        let texts: Vec<&str> = chunks.iter().map(|chunk| chunk.text.as_str()).collect();
        assert_eq!(texts, ["abc", "def", "gh"]);
    }

    #[test]
    fn word_wrap_returns_one_empty_chunk_for_empty_or_zero_width() {
        assert_eq!(
            word_wrap_line("", 10, None),
            vec![TextChunk {
                text: String::new(),
                start: 0,
                end: 0
            }]
        );
        assert_eq!(word_wrap_line("abc", 0, None).len(), 1);
        assert!(word_wrap_line("abc", 0, None)[0].text.is_empty());
    }

    #[test]
    fn word_wrap_re_wraps_an_atomic_segment_wider_than_the_line() {
        let marker = "[paste #1 +12 lines]";
        let chunks = word_wrap_line(marker, 6, None);
        let joined: String = chunks.iter().map(|chunk| chunk.text.as_str()).collect();
        assert_eq!(joined, marker);
        assert!(chunks.iter().all(|chunk| visible_width(&chunk.text) <= 6));
    }

    #[test]
    fn cursor_moves_grapheme_by_grapheme_in_byte_offsets() {
        let mut editor = editor();
        editor.set_text("a🙂e\u{301}b");
        assert_eq!(editor.cursor(), (0, 9));
        editor.handle_input("\x1b[D");
        assert_eq!(editor.cursor(), (0, 8), "before the b");
        editor.handle_input("\x1b[D");
        assert_eq!(editor.cursor(), (0, 5), "before the combining e");
        editor.handle_input("\x1b[C");
        assert_eq!(editor.cursor(), (0, 8));
    }

    #[test]
    fn backspace_deletes_one_grapheme() {
        let mut editor = editor();
        editor.set_text("a🙂e\u{301}");
        editor.handle_input("\x7f");
        assert_eq!(editor.text(), "a🙂");
        editor.handle_input("\x7f");
        assert_eq!(editor.text(), "a");
    }

    #[test]
    fn undo_coalesces_word_characters_and_splits_on_whitespace() {
        let mut editor = editor();
        type_text(&mut editor, "foo bar");
        assert_eq!(editor.text(), "foo bar");
        editor.handle_input("\x1f");
        assert_eq!(
            editor.text(),
            "foo",
            "undo removes the word after the space"
        );
        editor.handle_input("\x1f");
        assert_eq!(editor.text(), "", "the second undo removes the first word");
    }

    #[test]
    fn undo_restores_the_cursor_and_paste_registry() {
        let mut editor = editor();
        editor.handle_input(&large_paste("a"));
        assert_eq!(editor.text(), "[paste #1 +12 lines]");
        editor.handle_input("\x1f");
        assert_eq!(editor.text(), "");
        assert_eq!(editor.expanded_text(), "", "the registry is restored too");
    }

    #[test]
    fn paste_marker_moves_and_deletes_as_one_unit() {
        let mut editor = editor();
        editor.handle_input(&large_paste("line "));
        assert_eq!(editor.text(), "[paste #1 +12 lines]");
        assert_eq!(editor.cursor(), (0, 20));

        editor.handle_input("\x1b[D");
        assert_eq!(editor.cursor(), (0, 0), "the whole marker is one step");
        editor.handle_input("\x1b[C");
        assert_eq!(editor.cursor(), (0, 20));

        editor.handle_input("\x7f");
        assert_eq!(
            editor.text(),
            "",
            "backspace deletes the marker, not one character"
        );
        assert_eq!(editor.expanded_text(), "");
    }

    #[test]
    fn deleting_a_paste_marker_renumbers_the_later_ones() {
        let mut editor = editor();
        editor.handle_input(&large_paste("first"));
        type_text(&mut editor, " ");
        editor.handle_input(&large_paste("second"));
        assert_eq!(editor.text(), "[paste #1 +12 lines] [paste #2 +12 lines]");

        editor.handle_input("\x1b[H");
        editor.handle_input("\x1b[C");
        editor.handle_input("\x7f");
        assert_eq!(editor.text(), " [paste #1 +12 lines]");
        let expected = format!(
            " {}",
            (0..12)
                .map(|index| format!("second{index}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert_eq!(
            editor.expanded_text(),
            expected,
            "the remaining marker points at the second paste"
        );
    }

    #[test]
    fn kill_word_then_yank_round_trips() {
        let mut editor = editor();
        editor.set_text("abc def");
        editor.handle_input("\x05");
        editor.handle_input("\x17");
        assert_eq!(editor.text(), "abc ");
        editor.handle_input("\x19");
        assert_eq!(editor.text(), "abc def");
    }

    #[test]
    fn yank_pop_cycles_through_kill_ring_entries() {
        let mut editor = editor();
        editor.set_text("one two");
        // Two separate kills: the cursor move to the line start ends the kill sequence.
        editor.handle_input("\x17");
        editor.handle_input("\x1b[H");
        editor.handle_input("\x0b");
        assert_eq!(editor.text(), "");

        editor.handle_input("\x19");
        assert_eq!(editor.text(), "one ", "the newest kill is yanked first");
        editor.handle_input("\x1by");
        assert_eq!(editor.text(), "two", "yank-pop rotates to the earlier kill");
    }

    #[test]
    fn history_navigation_restores_the_draft() {
        let mut editor = editor();
        editor.add_to_history("one");
        editor.add_to_history("two");
        type_text(&mut editor, "draft");

        // The first Up only moves to the line start: history browsing needs column 0 or an empty
        // draft, matching the original's guard.
        editor.handle_input("\x1b[A");
        assert_eq!(editor.text(), "draft");
        assert_eq!(editor.cursor(), (0, 0));
        editor.handle_input("\x1b[A");
        assert_eq!(editor.text(), "two");
        editor.handle_input("\x1b[A");
        assert_eq!(editor.text(), "one");
        editor.handle_input("\x1b[B");
        assert_eq!(editor.text(), "two");
        editor.handle_input("\x1b[B");
        assert_eq!(editor.text(), "draft");
    }

    #[test]
    fn enter_submits_the_trimmed_expanded_text() {
        let mut editor = editor();
        let submitted = Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = Rc::clone(&submitted);
        editor.on_submit = Some(Box::new(move |text| {
            sink.borrow_mut().push(text.to_string())
        }));

        editor.handle_input(&large_paste("x"));
        editor.handle_input("\r");
        assert_eq!(submitted.borrow().len(), 1);
        assert!(submitted.borrow()[0].starts_with("x0\nx1"));
        assert_eq!(editor.text(), "");
    }

    #[test]
    fn disabled_submit_keeps_the_text() {
        let mut editor = editor();
        editor.disable_submit = true;
        type_text(&mut editor, "keep");
        editor.handle_input("\r");
        assert_eq!(editor.text(), "keep");
    }

    #[test]
    fn the_viewport_scrolls_to_keep_the_cursor_visible() {
        let mut editor = editor();
        editor.set_terminal_rows(10);
        let text: Vec<String> = (0..12).map(|index| format!("row {index}")).collect();
        editor.set_text(&text.join("\n"));

        let rendered = editor.render(20);
        // Five visible rows plus the two rules.
        assert_eq!(rendered.len(), 7);
        assert!(
            rendered[0].contains("↑ 7 more"),
            "top rule: {:?}",
            rendered[0]
        );
        assert!(
            rendered[5].contains("row 11"),
            "the cursor line is visible: {:?}",
            rendered[5]
        );
    }

    #[test]
    fn trigger_pattern_requires_a_token_boundary() {
        let editor = editor();
        assert!(editor.matches_trigger_pattern("@src"));
        assert!(editor.matches_trigger_pattern("look at (@src"));
        assert!(editor.matches_trigger_pattern("日本，@"));
        assert!(!editor.matches_trigger_pattern("mail@host"));
        assert!(!editor.matches_trigger_pattern("@src/foo bar"));
        assert!(!editor.matches_trigger_pattern("@\"a b\""));
        assert!(editor.matches_trigger_pattern("@\"a b"));
    }

    #[test]
    fn insert_text_at_cursor_is_one_undo_step() {
        let mut editor = editor();
        editor.set_text("ac");
        editor.handle_input("\x1b[D");
        editor.insert_text_at_cursor("b");
        assert_eq!(editor.text(), "abc");
        editor.handle_input("\x1f");
        assert_eq!(editor.text(), "ac");
    }

    /// The menu resolves a typed command name to the command, never to a skill that merely contains it.
    ///
    /// The list is the host's shape - commands first, then the skills - and `help` is offered next to
    /// `skill:ponytail-help`. Enter inside that menu applies the highlighted row and submits it, so a
    /// menu that lacked the command would turn `/help` into `/skill:ponytail-help`: this is what the
    /// pre-fix host showed, because its provider offered the skills and no builtin commands.
    #[test]
    fn confirming_slash_help_runs_the_command_not_a_skill_that_contains_the_word() {
        use crate::autocomplete::{CombinedAutocompleteProvider, CommandEntry, SlashCommand};

        let mut editor = editor();
        editor.set_autocomplete_provider(Box::new(CombinedAutocompleteProvider::new(
            vec![
                CommandEntry::Command(SlashCommand::new("help").with_description("Show help")),
                CommandEntry::Command(
                    SlashCommand::new("skill:ponytail-help").with_description("Ponytail's help"),
                ),
            ],
            "/tmp".to_owned(),
        )));
        let submitted = Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = Rc::clone(&submitted);
        editor.on_submit = Some(Box::new(move |text| {
            sink.borrow_mut().push(text.to_string())
        }));

        type_text(&mut editor, "/help");
        assert!(
            editor.is_showing_autocomplete(),
            "the menu offers both `help` and the skill"
        );
        editor.handle_input("\r");
        assert_eq!(
            *submitted.borrow(),
            ["/help"],
            "Enter runs the typed command, not the skill the menu also lists"
        );
    }

    /// The exact typed name wins the highlighted row even when another row is listed first.
    ///
    /// A provider may answer unfiltered and unsorted (an extension's argument completer does), so the
    /// selection cannot rely on the provider's order: `get_best_autocomplete_match_index` is what makes
    /// Enter keep `help` instead of the skill row that precedes it.
    #[test]
    fn confirming_an_exact_typed_name_ignores_a_skill_row_listed_first() {
        use crate::autocomplete::{CombinedAutocompleteProvider, CommandEntry, SlashCommand};

        let mut command = SlashCommand::new("run");
        command.get_argument_completions = Some(Box::new(|_prefix| {
            Some(vec![
                AutocompleteItem::new("skill:ponytail-help", "skill:ponytail-help"),
                AutocompleteItem::new("help", "help"),
            ])
        }));
        let mut editor = editor();
        editor.set_autocomplete_provider(Box::new(CombinedAutocompleteProvider::new(
            vec![CommandEntry::Command(command)],
            "/tmp".to_owned(),
        )));

        type_text(&mut editor, "/run help");
        assert!(editor.is_showing_autocomplete());
        editor.handle_input("\r");
        assert_eq!(
            editor.text(),
            "/run help",
            "the exact typed name is kept, not the skill row listed above it"
        );
    }
}
