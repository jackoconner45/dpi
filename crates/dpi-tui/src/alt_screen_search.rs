// Alt-screen transcript search: corpus building, match finding, navigation and highlighting.
//
// Ported from packages/tui/src/alt-screen-search.ts. The rendered transcript is not a document:
// each row is a string with styling codes (and possibly an OSC 8 hyperlink), and a match may span
// rows. So the searchable corpus is not the rows themselves but the runs of non-space text inside
// them, joined by single spaces, with a span mapping every corpus offset back to (row, column).
//
// Two parts of the original's search live in `tui-alt-screen.ts` rather than here, because they read
// the layout frame: the selection step in `refreshSearch` and the scroll-to-match and highlight
// compositing in `refreshSearch`/`applySearchHighlights`. Those steps are pure arithmetic over the
// matches, so the port keeps them here ([`select_alt_screen_search_match`], [`reveal_alt_screen_search_match`],
// [`highlight_search_line`]) and leaves only the layout lookup - which box is the primary scroll
// view, where its rows land on screen - to the renderer.
//
// Deviation, stated because it is a real difference in implementation rather than behaviour: the
// original matches with `new RegExp(escapedQuery, "giu")`. Rust has no regex crate here, and a
// regex would not reproduce JavaScript's case-insensitive comparison anyway, so the matcher walks the
// literal query and compares code points through a case-fold table extracted from V8
// (`unicode::casefold`). Matching is leftmost and non-overlapping, like `matchAll` with the `g` flag,
// and the query is escaped, so every character is literal in both implementations.

use crate::ansi::{extract_ansi_code, strip_terminal_sequences};
use crate::component::{Component, MouseEvent, MouseResult};
use crate::components::input::{Input, InputOptions};
use crate::components::style::{NavigationButtonStyle, Painter};
use crate::keybindings::get_keybindings;
use crate::transform::{slice_by_column, truncate_to_width};
use crate::unicode::casefold::CASEFOLD;
use crate::width::{graphemes, is_printable_ascii, visible_width};

use std::any::Any;
use std::cell::Cell;
use std::rc::Rc;

/// A highlighted column range on one transcript row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AltScreenSearchSegment {
    pub row: usize,
    /// First highlighted column, inclusive.
    pub start_col: usize,
    /// Last highlighted column, exclusive.
    pub end_col: usize,
}

/// One match: the segments it covers, in row order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AltScreenSearchMatch {
    pub segments: Vec<AltScreenSearchSegment>,
}

/// What [`AltScreenSearchIndex::search`] found and whether it had to recompute.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AltScreenSearchResult {
    pub matches: Vec<AltScreenSearchMatch>,
    /// The corpus or the query changed, so the matches are new rather than reused.
    pub changed: bool,
}

/// Which match the renderer should select next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AltScreenSearchSelectionMode {
    /// The query changed: select the first match at or below the anchor row.
    Query,
    /// Keep the current selection, as a repaint with unchanged input does.
    Retain,
    /// The next match, wrapping past the last one.
    Next,
    /// The previous match, wrapping before the first one.
    Previous,
}

/// The selected match after a selection step.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AltScreenSearchSelection {
    /// Index into the matches, `None` when there are none.
    pub index: Option<usize>,
    /// [`get_alt_screen_search_match_key`] of the selected match, `None` when there is none. The key is what
    /// survives a corpus change, because indices shift when a row above the selection changes.
    pub key: Option<String>,
}

/// A cached searchable copy of the transcript.
///
/// The corpus is rebuilt only when a row changed, and the matches only when the corpus or the
/// normalized query changed. A repaint with the same transcript and query therefore costs two
/// comparisons per row and no allocation of match data, which is what keeps a wheel-scroll frame
/// cheap while a search is open.
#[derive(Debug, Clone, Default)]
pub struct AltScreenSearchIndex {
    source_lines: Option<Vec<String>>,
    corpus: Option<Corpus>,
    normalized_query: Option<String>,
    matches: Vec<AltScreenSearchMatch>,
}

impl AltScreenSearchIndex {
    /// The matches, as of the last [`Self::search`] that reported `changed`.
    pub fn matches(&self) -> &[AltScreenSearchMatch] {
        &self.matches
    }

    /// Find the matches of `query` in `lines`, reusing the cached corpus and matches when neither
    /// changed.
    pub fn search(&mut self, lines: &[String], query: &str) -> AltScreenSearchResult {
        let source_changed = self.source_lines.as_ref().is_none_or(|source| {
            source.len() != lines.len() || source.iter().zip(lines).any(|(old, new)| old != new)
        });
        if source_changed || self.corpus.is_none() {
            self.source_lines = Some(lines.to_vec());
            self.corpus = Some(build_corpus(lines));
        }

        let normalized_query = normalize_query(query);
        let changed = source_changed || self.normalized_query.as_deref() != Some(&normalized_query);
        if changed {
            self.normalized_query = Some(normalized_query.clone());
            let corpus = self.corpus.as_ref().expect("corpus is built above");
            self.matches = find_corpus_matches(corpus, &normalized_query);
        }
        AltScreenSearchResult {
            matches: self.matches.clone(),
            changed,
        }
    }
}

/// Find the matches of `query` in `lines`, with no cache between calls.
pub fn find_alt_screen_search_matches(lines: &[String], query: &str) -> Vec<AltScreenSearchMatch> {
    let normalized_query = normalize_query(query);
    if normalized_query.is_empty() {
        return Vec::new();
    }
    find_corpus_matches(&build_corpus(lines), &normalized_query)
}

/// A match's identity across corpus changes: first row and column to last row and column.
pub fn get_alt_screen_search_match_key(match_: &AltScreenSearchMatch) -> String {
    match (match_.segments.first(), match_.segments.last()) {
        (Some(first), Some(last)) => format!(
            "{}:{}:{}:{}",
            first.row, first.start_col, last.row, last.end_col
        ),
        _ => String::new(),
    }
}

/// Select the match `mode` asks for, given the previous selection and the scroll anchor.
///
/// `selected_index` is signed the way the original's `-1` sentinel is: it reports "no selection"
/// without a second flag, and [`AltScreenSearchSelection::index`] is where that becomes an `Option`.
pub fn select_alt_screen_search_match(
    matches: &[AltScreenSearchMatch],
    mode: AltScreenSearchSelectionMode,
    selected_index: i64,
    selected_key: Option<&str>,
    anchor_row: usize,
    changed: bool,
) -> AltScreenSearchSelection {
    if matches.is_empty() {
        return AltScreenSearchSelection::default();
    }

    // After a corpus change the indices moved, so the selection is recovered by key; when nothing
    // changed the index is still valid.
    let exact_index = if changed {
        selected_key.and_then(|key| {
            matches
                .iter()
                .position(|match_| get_alt_screen_search_match_key(match_) == key)
        })
    } else if selected_index >= 0 {
        usize::try_from(selected_index).ok()
    } else {
        None
    };
    let last = matches.len() as i64 - 1;
    // The original's `Math.min(selectedIndex, matches.length - 1)` keeps -1 negative, which is how
    // "no previous selection" reaches the wrap branches below.
    let base = exact_index.map_or(selected_index.min(last), |index| index as i64);

    let index = match mode {
        AltScreenSearchSelectionMode::Query => {
            let anchor_row_of = |match_: &AltScreenSearchMatch| {
                match_.segments.first().map_or(0, |segment| segment.row)
            };
            let (mut low, mut high) = (0usize, matches.len());
            while low < high {
                let middle = low + (high - low) / 2;
                if anchor_row_of(&matches[middle]) < anchor_row {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            // Past the last match the search wraps to the first, which is what scrolling to the top
            // with a live query should select.
            if low < matches.len() { low } else { 0 }
        }
        AltScreenSearchSelectionMode::Next => {
            if base < 0 {
                0
            } else {
                ((base + 1) % matches.len() as i64) as usize
            }
        }
        AltScreenSearchSelectionMode::Previous => {
            if base < 0 {
                matches.len() - 1
            } else {
                (base - 1 + matches.len() as i64) as usize
            }
        }
        AltScreenSearchSelectionMode::Retain => base.clamp(0, last) as usize,
    };

    AltScreenSearchSelection {
        index: Some(index),
        key: Some(get_alt_screen_search_match_key(&matches[index])),
    }
}

/// The scroll offset that reveals the match at `index`, or `scroll_top` when it is already visible.
///
/// The original scrolls a third of a viewport above the match so the selection lands with context
/// rather than at the very top, and only scrolls at all when the match is off screen.
pub fn reveal_alt_screen_search_match(
    matches: &[AltScreenSearchMatch],
    index: Option<usize>,
    scroll_top: usize,
    viewport_height: usize,
) -> usize {
    if viewport_height == 0 {
        return scroll_top;
    }
    let Some(selected) = index.and_then(|index| matches.get(index)) else {
        return scroll_top;
    };
    let (Some(first), Some(last)) = (selected.segments.first(), selected.segments.last()) else {
        return scroll_top;
    };
    let visible_bottom = scroll_top + viewport_height - 1;
    if first.row < scroll_top || last.row > visible_bottom {
        // `usize` subtraction would wrap above the content start; the scroll view clamps to 0 anyway.
        return (first.row).saturating_sub(viewport_height / 3);
    }
    scroll_top
}

/// A highlight range on one row, as [`highlight_search_line`] takes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AltScreenSearchHighlightRange {
    pub start_col: usize,
    pub end_col: usize,
    /// Whether this is the selected match, which uses the current-match style.
    pub current: bool,
}

/// Style a piece of a line while keeping every ANSI code inside it.
///
/// The transcript rows are already styled, and a search match may start or end inside a styled run.
/// Wrapping the whole slice would drop the codes that were open across it, so each plain run between
/// codes is styled on its own and the codes are copied through unchanged.
pub fn highlight_search_text(
    text: &str,
    current: bool,
    match_style: &Painter,
    current_match_style: &Painter,
) -> String {
    let style = if current {
        current_match_style
    } else {
        match_style
    };
    let mut result = String::new();
    let mut plain_start = 0usize;
    let mut index = 0usize;
    while index < text.len() {
        let Some(ansi) = extract_ansi_code(text, index) else {
            index += text[index..].chars().next().map_or(1, char::len_utf8);
            continue;
        };
        if index > plain_start {
            result.push_str(&style(&text[plain_start..index]));
        }
        result.push_str(ansi.code);
        index += ansi.len;
        plain_start = index;
    }
    if plain_start < text.len() {
        result.push_str(&style(&text[plain_start..]));
    }
    result
}

/// Composite the highlight ranges of one row onto the row, keeping its existing styling.
///
/// Ranges are applied from the rightmost to the leftmost so the earlier ones' columns stay valid:
/// the styles inserted for a later range are zero-width, so a re-slice at an earlier column still
/// lands on the same cell.
pub fn highlight_search_line(
    line: &str,
    ranges: &mut [AltScreenSearchHighlightRange],
    match_style: &Painter,
    current_match_style: &Painter,
) -> String {
    let line_width = visible_width(line);
    ranges.sort_by_key(|range| std::cmp::Reverse(range.start_col));
    let mut line = line.to_string();
    for range in ranges {
        let start_col = range.start_col.min(line_width);
        let end_col = range.end_col.min(line_width);
        if end_col <= start_col {
            continue;
        }
        let before = slice_by_column(&line, 0, start_col, true);
        let highlighted = slice_by_column(&line, start_col, end_col - start_col, true);
        let after = slice_by_column(&line, end_col, line_width - end_col, true);
        line = format!(
            "{before}{}{after}",
            highlight_search_text(
                &highlighted,
                range.current,
                match_style,
                current_match_style
            )
        );
    }
    line
}

/// Replace each run of JavaScript whitespace with one space and trim, as `normalizeQuery` does.
fn normalize_query(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    let mut in_run = false;
    for ch in query.chars() {
        if crate::transform::is_whitespace_char(ch) {
            in_run = true;
            continue;
        }
        if in_run && !out.is_empty() {
            out.push(' ');
        }
        in_run = false;
        out.push(ch);
    }
    out
}

/// The case-fold key of a code point under JavaScript's `i` regex flag.
fn fold_key(ch: char) -> u32 {
    let cp = u32::from(ch);
    match CASEFOLD.binary_search_by(|(folded, _)| folded.cmp(&cp)) {
        Ok(index) => CASEFOLD[index].1,
        Err(_) => cp,
    }
}

/// Every occurrence of `query` in `text`, as (start, end) UTF-16 offsets, leftmost and
/// non-overlapping like `matchAll` with the `g` flag.
///
/// Offsets are UTF-16 code units because the original's spans and match indices are: an astral
/// character occupies two of them, and the span lookup compares those offsets. Every case-fold class
/// holds code points of one UTF-16 length, so a match never splits a surrogate pair.
fn find_literal_matches(text: &str, query: &str) -> Vec<(usize, usize)> {
    let query: Vec<u32> = query.chars().map(fold_key).collect();
    if query.is_empty() {
        return Vec::new();
    }

    let chars: Vec<char> = text.chars().collect();
    // UTF-16 offset of every char boundary, so a match index can be reported in the original's unit.
    let mut offsets = Vec::with_capacity(chars.len() + 1);
    let mut offset = 0usize;
    for ch in &chars {
        offsets.push(offset);
        offset += ch.len_utf16();
    }
    offsets.push(offset);

    let mut matches = Vec::new();
    let mut start = 0usize;
    while start + query.len() <= chars.len() {
        let matched = query
            .iter()
            .zip(&chars[start..start + query.len()])
            .all(|(expected, actual)| *expected == fold_key(*actual));
        if matched {
            matches.push((offsets[start], offsets[start + query.len()]));
            // Non-overlapping, as `matchAll` continues at the match end.
            start += query.len();
        } else {
            start += 1;
        }
    }
    matches
}

// =============================================================================
// Corpus building
// =============================================================================

/// A run of non-space text in one row, and where it sits in the corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SourceSpan {
    /// First UTF-16 unit of the run in the corpus text.
    text_start: usize,
    /// One past the last UTF-16 unit of the run.
    text_end: usize,
    row: usize,
    start_col: usize,
    end_col: usize,
    /// Whether one column is one UTF-16 unit, so a partial match maps onto columns arithmetically.
    linear_columns: bool,
}

/// The searchable text plus its span mapping.
///
/// `text_start`/`text_end` count UTF-16 code units, matching the offsets `find_literal_matches`
/// reports; the string itself is UTF-8, so the two are never used to index it.
#[derive(Debug, Clone, Default)]
struct Corpus {
    text: String,
    spans: Vec<SourceSpan>,
}

/// Build the searchable corpus from rendered rows.
///
/// Rows are stripped of terminal sequences first: a match must never land inside an escape code, and
/// the column mapping is in visible cells, which the codes do not occupy.
fn build_corpus(lines: &[String]) -> Corpus {
    let mut text = String::new();
    let mut spans = Vec::new();
    let mut text_length = 0usize;
    let mut pending_separator = false;

    for (row, line) in lines.iter().enumerate() {
        let line = strip_terminal_sequences(line);
        let mut column = 0usize;

        // Rendered transcripts are overwhelmingly ASCII. Index complete non-space runs at once
        // instead of segmenting and allocating one mapping per cell.
        if is_printable_ascii(&line) {
            let bytes = line.as_bytes();
            let mut index = 0usize;
            while index < bytes.len() {
                if bytes[index] == b' ' {
                    if text_length > 0 {
                        pending_separator = true;
                    }
                    column += 1;
                    index += 1;
                    continue;
                }
                let mut end = index + 1;
                while end < bytes.len() && bytes[end] != b' ' {
                    end += 1;
                }
                if pending_separator {
                    text.push(' ');
                    text_length += 1;
                    pending_separator = false;
                }
                let run = &line[index..end];
                spans.push(SourceSpan {
                    text_start: text_length,
                    text_end: text_length + run.len(),
                    row,
                    start_col: column,
                    end_col: column + run.len(),
                    linear_columns: true,
                });
                text.push_str(run);
                text_length += run.len();
                column += run.len();
                index = end;
            }
        } else {
            for grapheme in graphemes(&line) {
                let width = visible_width(grapheme);
                if !grapheme.is_empty()
                    && grapheme.chars().all(crate::transform::is_whitespace_char)
                {
                    if text_length > 0 {
                        pending_separator = true;
                    }
                    column += width;
                    continue;
                }
                if pending_separator {
                    text.push(' ');
                    text_length += 1;
                    pending_separator = false;
                }
                let units = grapheme.encode_utf16().count();
                spans.push(SourceSpan {
                    text_start: text_length,
                    text_end: text_length + units,
                    row,
                    start_col: column,
                    end_col: column + width,
                    // A multi-cell grapheme cannot be cut in half by a match, so a partial overlap
                    // highlights the whole cluster.
                    linear_columns: false,
                });
                text.push_str(grapheme);
                text_length += units;
                column += width;
            }
        }
        if text_length > 0 {
            pending_separator = true;
        }
    }

    Corpus { text, spans }
}

/// Map the matches of `normalized_query` onto row/column segments.
///
/// Both span and match offsets are UTF-16 units of the same corpus string, so the span scan is a
/// single forward walk: `span_index` only ever moves forward, because matches are reported in order
/// and never overlap.
fn find_corpus_matches(corpus: &Corpus, normalized_query: &str) -> Vec<AltScreenSearchMatch> {
    if normalized_query.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut span_index = 0usize;

    for (start, end) in find_literal_matches(&corpus.text, normalized_query) {
        while span_index < corpus.spans.len() && corpus.spans[span_index].text_end <= start {
            span_index += 1;
        }

        let mut segments: Vec<AltScreenSearchSegment> = Vec::new();
        for span in &corpus.spans[span_index..] {
            if span.text_start >= end {
                break;
            }
            if span.text_end <= start {
                continue;
            }
            let (start_col, end_col) = if span.linear_columns {
                (
                    span.start_col + start.max(span.text_start) - span.text_start,
                    span.start_col + end.min(span.text_end) - span.text_start,
                )
            } else {
                (span.start_col, span.end_col)
            };
            match segments.last_mut() {
                // Two spans of the same row that touch in columns (a separator that happens to match
                // a query space) are one highlight rather than two abutting ones.
                Some(previous) if previous.row == span.row && start_col <= previous.end_col => {
                    previous.end_col = previous.end_col.max(end_col);
                }
                _ => segments.push(AltScreenSearchSegment {
                    row: span.row,
                    start_col,
                    end_col,
                }),
            }
        }
        while span_index < corpus.spans.len() && corpus.spans[span_index].text_end <= end {
            span_index += 1;
        }
        if !segments.is_empty() {
            matches.push(AltScreenSearchMatch { segments });
        }
    }

    matches
}

// =============================================================================
// The search box
// =============================================================================

/// The search overlay: a query input, a result count and previous/next buttons.
///
/// The button hit boxes are recorded during [`Component::render`] and kept in `Cell`s, the way
/// [`Input`] records the column its last frame started at: a render takes `&self` but the mouse
/// handler needs the columns of the frame that was just painted.
pub struct AltScreenSearchComponent {
    input: Input,
    on_query_change: Box<dyn FnMut(&str)>,
    navigation_button_style: NavigationButtonStyle,
    result_count: usize,
    /// Selected match index, `-1` before the first selection, mirroring `setResult`.
    result_index: i64,
    previous_button_start: Cell<isize>,
    previous_button_end: Cell<isize>,
    next_button_start: Cell<isize>,
    next_button_end: Cell<isize>,
    hovered_navigation_direction: Option<i8>,
    focused: bool,
}

impl AltScreenSearchComponent {
    /// A search box reporting query changes through `on_query_change`.
    ///
    /// `navigation_button_style` paints the previous/next buttons and is told whether the pointer
    /// hovers them, so a theme can highlight them.
    pub fn new(
        on_query_change: Box<dyn FnMut(&str)>,
        navigation_button_style: NavigationButtonStyle,
    ) -> Self {
        Self {
            input: Input::new(InputOptions {
                prompt: " ".to_string(),
                placeholder: "Find in transcript".to_string(),
                placeholder_style: Rc::new(|text| format!("\x1b[2m{text}\x1b[22m")),
            }),
            on_query_change,
            navigation_button_style,
            result_count: 0,
            result_index: -1,
            previous_button_start: Cell::new(-1),
            previous_button_end: Cell::new(-1),
            next_button_start: Cell::new(-1),
            next_button_end: Cell::new(-1),
            hovered_navigation_direction: None,
            focused: false,
        }
    }

    /// The current query.
    pub fn query(&self) -> &str {
        self.input.value()
    }

    /// Report the selection for the result count line.
    pub fn set_result(&mut self, index: i64, count: usize) {
        self.result_index = index;
        self.result_count = count;
    }

    /// Which navigation button is at a component-relative cell, if any.
    pub fn navigation_direction_at(&self, row: usize, column: isize) -> Option<i8> {
        if row != 2 {
            return None;
        }
        if column >= self.previous_button_start.get() && column < self.previous_button_end.get() {
            return Some(-1);
        }
        if column >= self.next_button_start.get() && column < self.next_button_end.get() {
            return Some(1);
        }
        None
    }

    /// Set which navigation button is hovered, returning whether that changed the frame.
    pub fn set_hovered_navigation_direction(&mut self, direction: Option<i8>) -> bool {
        if direction == self.hovered_navigation_direction {
            return false;
        }
        self.hovered_navigation_direction = direction;
        true
    }

    /// The selected match index as reported by [`Self::set_result`].
    pub fn result_index(&self) -> i64 {
        self.result_index
    }
}

impl Component for AltScreenSearchComponent {
    fn render(&self, width: usize) -> Vec<String> {
        let safe_width = width.max(1);
        let inner_width = safe_width.saturating_sub(2);

        let keybindings = get_keybindings();
        let previous_key = format_key(
            keybindings
                .get_keys("tui.altScreen.searchPrevious")
                .first()
                .map(|key| key.as_str()),
        );
        let next_key = format_key(
            keybindings
                .get_keys("tui.altScreen.searchNext")
                .first()
                .map(|key| key.as_str()),
        );

        let query = self.query();
        let result = if query.is_empty() {
            String::new()
        } else if self.result_count == 0 {
            "No matches".to_string()
        } else {
            format!("{}/{}", self.result_index + 1, self.result_count)
        };
        let result_space = inner_width.saturating_sub(3);
        let visible_result = truncate_to_width(&result, result_space, "", false);
        let result_text = if visible_result.is_empty() {
            String::new()
        } else {
            format!("\x1b[2m {visible_result} \x1b[22m")
        };
        let input_width = inner_width.saturating_sub(visible_width(&result_text));
        let input_line = truncate_to_width(
            &self
                .input
                .render(input_width.max(1))
                .first()
                .cloned()
                .unwrap_or_default(),
            input_width,
            "",
            false,
        );
        let input_padding = " ".repeat(input_width.saturating_sub(visible_width(&input_line)));
        let content = format!("{input_line}{input_padding}{result_text}");

        let mut previous_button = format!("↑ {previous_key}");
        let mut next_button = format!("↓ {next_key}");
        let mut separator = " · ".to_string();
        let outer_gap_width = 1usize;
        // One column is always left for the box borders and the gap; the buttons only show when
        // their labels fit in what remains.
        let available_controls_width = inner_width.saturating_sub(outer_gap_width * 2 + 1);
        let mut controls_width = visible_width(&previous_button)
            + visible_width(&separator)
            + visible_width(&next_button);
        if controls_width > available_controls_width {
            previous_button = "↑".to_string();
            next_button = "↓".to_string();
            separator = " ".to_string();
            controls_width = visible_width(&previous_button)
                + visible_width(&separator)
                + visible_width(&next_button);
        }
        let show_buttons = controls_width <= available_controls_width;
        let rendered_buttons = if show_buttons {
            format!(
                "{}{separator}{}",
                (self.navigation_button_style)(
                    &previous_button,
                    self.hovered_navigation_direction == Some(-1)
                ),
                (self.navigation_button_style)(
                    &next_button,
                    self.hovered_navigation_direction == Some(1)
                )
            )
        } else {
            String::new()
        };
        let outer_gaps_width = if show_buttons { outer_gap_width * 2 } else { 0 };
        // A rule is only drawn beside the buttons when there is space left for one.
        let right_rule_width = usize::from(
            !rendered_buttons.is_empty() && inner_width > controls_width + outer_gaps_width,
        );
        let left_rule_width = inner_width.saturating_sub(
            if show_buttons { controls_width } else { 0 } + outer_gaps_width + right_rule_width,
        );

        // The hit boxes are signed because -1 marks "no button", so a hit test never matches one
        // that was not drawn. Columns are clamped far below `isize::MAX` by the box width.
        let width_as_isize = |text: &str| visible_width(text) as isize;
        let previous_start = 1 + left_rule_width as isize + outer_gap_width as isize;
        let (previous_start, previous_end, next_start, next_end) = if show_buttons {
            let previous_end = previous_start + width_as_isize(&previous_button);
            let next_start = previous_end + width_as_isize(&separator);
            let next_end = next_start + width_as_isize(&next_button);
            (previous_start, previous_end, next_start, next_end)
        } else {
            (-1, -1, -1, -1)
        };
        self.previous_button_start.set(previous_start);
        self.previous_button_end.set(previous_end);
        self.next_button_start.set(next_start);
        self.next_button_end.set(next_end);

        if safe_width == 1 {
            return vec!["┌".to_string(), "│".to_string(), "└".to_string()];
        }
        let padding = "─".repeat(inner_width);
        let button_gap = if rendered_buttons.is_empty() { "" } else { " " };
        vec![
            format!("┌{padding}┐"),
            format!("│{content}│"),
            format!(
                "└{}{button_gap}{rendered_buttons}{button_gap}{}┘",
                "─".repeat(left_rule_width),
                "─".repeat(right_rule_width)
            ),
        ]
    }

    fn handle_input(&mut self, data: &str) {
        let previous = self.input.value().to_string();
        self.input.handle_input(data);
        let query = self.input.value();
        if query != previous {
            (self.on_query_change)(query);
        }
    }

    fn handle_mouse(&mut self, _event: MouseEvent) -> MouseResult {
        MouseResult::ignored()
    }

    fn invalidate(&mut self) {
        self.input.invalidate();
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.input.set_focused(focused);
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Render a keybinding for the button labels, e.g. `Alt+Enter` or `Shift+Enter`.
///
/// Local macOS terminals label Alt as Option, which is the key the user actually presses. The
/// platform is a compile-time fact here, so the label is chosen once; the tests cover both by
/// calling the pure helper.
fn format_key(key: Option<&str>) -> String {
    format_key_for(key, cfg!(target_os = "macos"))
}

/// [`format_key`] for an explicit platform.
fn format_key_for(key: Option<&str>, is_macos: bool) -> String {
    let Some(key) = key else {
        return "Unbound".to_string();
    };
    key.split('+')
        .map(|part| {
            if is_macos && part.eq_ignore_ascii_case("alt") {
                return "Option".to_string();
            }
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    fn segments(matches: &[AltScreenSearchMatch]) -> Vec<Vec<(usize, usize, usize)>> {
        matches
            .iter()
            .map(|match_| {
                match_
                    .segments
                    .iter()
                    .map(|segment| (segment.row, segment.start_col, segment.end_col))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn an_empty_query_finds_nothing() {
        let source = lines(&["hello world"]);
        assert!(find_alt_screen_search_matches(&source, "").is_empty());
        assert!(find_alt_screen_search_matches(&source, "   ").is_empty());
        let mut index = AltScreenSearchIndex::default();
        let result = index.search(&source, "");
        assert!(result.matches.is_empty());
        assert!(result.changed);
    }

    #[test]
    fn matches_carry_their_row_and_columns() {
        let source = lines(&["hello world", "", "  two\tlines"]);
        let found = find_alt_screen_search_matches(&source, "world");
        assert_eq!(segments(&found), vec![vec![(0, 6, 11)]]);
        let found = find_alt_screen_search_matches(&source, "lines");
        // The tab counts as three cells, so the run starts at column 8 and ends at 13.
        assert_eq!(segments(&found), vec![vec![(2, 8, 13)]]);
    }

    #[test]
    fn a_match_can_span_rows_and_joins_into_one_segment_per_row() {
        let source = lines(&["alpha", "beta"]);
        let found = find_alt_screen_search_matches(&source, "alpha beta");
        assert_eq!(segments(&found), vec![vec![(0, 0, 5), (1, 0, 4)]]);
    }

    #[test]
    fn a_match_that_crosses_a_space_keeps_one_segment_per_run() {
        // The corpus joins runs with one space, so `one two` matches; the highlight stays on the two
        // runs rather than covering the gap, which is what the original's span mapping yields.
        let source = lines(&["one two"]);
        let found = find_alt_screen_search_matches(&source, "one two");
        assert_eq!(segments(&found), vec![vec![(0, 0, 3), (0, 4, 7)]]);
    }

    #[test]
    fn query_whitespace_collapses_like_the_original() {
        let source = lines(&["alpha", "beta"]);
        for query in ["alpha   beta", " alpha\tbeta ", "alpha\nbeta"] {
            assert_eq!(
                segments(&find_alt_screen_search_matches(&source, query)),
                vec![vec![(0, 0, 5), (1, 0, 4)]],
                "query {query:?}"
            );
        }
    }

    #[test]
    fn no_match_yields_nothing() {
        let source = lines(&["hello world"]);
        assert!(find_alt_screen_search_matches(&source, "xyz").is_empty());
        let mut index = AltScreenSearchIndex::default();
        assert!(index.search(&source, "xyz").matches.is_empty());
    }

    #[test]
    fn matching_is_case_insensitive_but_not_whitespace_insensitive() {
        let source = lines(&["Hello World"]);
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "hello world")),
            vec![vec![(0, 0, 5), (0, 6, 11)]]
        );
        // The normalizer collapses whitespace, so a doubled query space matches the single separator
        // the corpus inserts, and is reported as one segment per run either way.
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "hello  world")),
            vec![vec![(0, 0, 5), (0, 6, 11)]]
        );
    }

    #[test]
    fn javascript_case_folding_is_reproduced() {
        // V8's `i` flag: the Kelvin sign matches `k` and long s matches `s`, while dotless i does
        // not match `i`. Rust's own case mappings disagree on all three.
        let source = lines(&["K s i"]);
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "\u{212a}")),
            vec![vec![(0, 0, 1)]]
        );
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "\u{17f}")),
            vec![vec![(0, 2, 3)]]
        );
        assert!(find_alt_screen_search_matches(&source, "\u{131}").is_empty());
        // `ß` and `ẞ` fold together in both directions.
        assert_eq!(
            segments(&find_alt_screen_search_matches(
                &lines(&["Straße"]),
                "STRASSE"
            )),
            Vec::<Vec<(usize, usize, usize)>>::new()
        );
        assert_eq!(
            segments(&find_alt_screen_search_matches(
                &lines(&["STRAẞE"]),
                "straße"
            )),
            vec![vec![(0, 0, 6)]]
        );
    }

    #[test]
    fn matches_are_non_overlapping() {
        let source = lines(&["aaaa"]);
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "aa")),
            vec![vec![(0, 0, 2)], vec![(0, 2, 4)]]
        );
        assert_eq!(
            segments(&find_alt_screen_search_matches(&lines(&["ababa"]), "aba")),
            vec![vec![(0, 0, 3)]]
        );
    }

    #[test]
    fn several_matches_on_one_row_are_separate_entries() {
        let source = lines(&["foo bar foo"]);
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "foo")),
            vec![vec![(0, 0, 3)], vec![(0, 8, 11)]]
        );
    }

    #[test]
    fn matches_on_a_styled_row_hit_visible_columns_only() {
        let source = lines(&["\x1b[31mred\x1b[39m and \x1b[1mbold\x1b[22m"]);
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "red")),
            vec![vec![(0, 0, 3)]]
        );
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "bold")),
            vec![vec![(0, 8, 12)]]
        );
        // A match spanning a style boundary keeps the cells, not the codes.
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "and bold")),
            vec![vec![(0, 4, 7), (0, 8, 12)]]
        );
    }

    #[test]
    fn matches_on_a_row_with_a_hyperlink_hit_visible_columns() {
        let source = lines(&["\x1b]8;;https://example.com\x07link\x1b]8;;\x07 text"]);
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "link")),
            vec![vec![(0, 0, 4)]]
        );
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "text")),
            vec![vec![(0, 5, 9)]]
        );
    }

    #[test]
    fn cjk_rows_report_cell_columns_not_code_points() {
        let source = lines(&["日本語 テスト"]);
        // `日` and `本` are two cells each, so `語` starts at column 4 and `テスト` at column 7.
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "語")),
            vec![vec![(0, 4, 6)]]
        );
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "テスト")),
            vec![vec![(0, 7, 13)]]
        );
        // A partial match still highlights the whole wide cluster.
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "スト")),
            vec![vec![(0, 9, 13)]]
        );
    }

    #[test]
    fn empty_rows_between_runs_do_not_join_them() {
        let source = lines(&["first", "", "second"]);
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "first second")),
            vec![vec![(0, 0, 5), (2, 0, 6)]]
        );
        // A run of whitespace in the query collapses to the one separator the corpus inserts.
        assert_eq!(
            segments(&find_alt_screen_search_matches(&source, "first  second")),
            vec![vec![(0, 0, 5), (2, 0, 6)]]
        );
    }

    #[test]
    fn the_index_reuses_matches_until_a_row_or_the_query_changes() {
        let mut index = AltScreenSearchIndex::default();
        let source = lines(&["hello world"]);
        let first = index.search(&source, "world");
        assert!(first.changed);
        assert_eq!(segments(&first.matches), vec![vec![(0, 6, 11)]]);

        let again = index.search(&source, "world");
        assert!(!again.changed);
        assert_eq!(again.matches, first.matches);

        let query = index.search(&source, "hello");
        assert!(query.changed);
        assert_eq!(segments(&query.matches), vec![vec![(0, 0, 5)]]);

        let row = index.search(&lines(&["hello there"]), "hello");
        assert!(row.changed);
        assert_eq!(segments(&row.matches), vec![vec![(0, 0, 5)]]);
    }

    #[test]
    fn the_index_reports_a_changed_row_after_a_repaint() {
        let mut index = AltScreenSearchIndex::default();
        index.search(&lines(&["abc", "def"]), "abc");
        // Same length, different content: only the row comparison can notice.
        let result = index.search(&lines(&["abc", "xyz"]), "xyz");
        assert!(result.changed);
        assert_eq!(segments(&result.matches), vec![vec![(1, 0, 3)]]);
    }

    #[test]
    fn the_match_key_spans_first_to_last_segment() {
        let match_ = AltScreenSearchMatch {
            segments: vec![
                AltScreenSearchSegment {
                    row: 1,
                    start_col: 2,
                    end_col: 4,
                },
                AltScreenSearchSegment {
                    row: 2,
                    start_col: 3,
                    end_col: 7,
                },
            ],
        };
        assert_eq!(get_alt_screen_search_match_key(&match_), "1:2:2:7");
        assert_eq!(
            get_alt_screen_search_match_key(&AltScreenSearchMatch::default()),
            String::new()
        );
    }

    fn navigation_matches() -> Vec<AltScreenSearchMatch> {
        ["a", "b", "c"]
            .iter()
            .enumerate()
            .map(|(row, _)| AltScreenSearchMatch {
                segments: vec![AltScreenSearchSegment {
                    row: row * 10,
                    start_col: 0,
                    end_col: 1,
                }],
            })
            .collect()
    }

    #[test]
    fn next_and_previous_wrap_around() {
        let matches = navigation_matches();
        let selected = select_alt_screen_search_match(
            &matches,
            AltScreenSearchSelectionMode::Next,
            2,
            None,
            0,
            false,
        );
        assert_eq!(selected.index, Some(0));
        let selected = select_alt_screen_search_match(
            &matches,
            AltScreenSearchSelectionMode::Previous,
            0,
            None,
            0,
            false,
        );
        assert_eq!(selected.index, Some(2));
        // With no selection at all, next starts at the first and previous at the last.
        assert_eq!(
            select_alt_screen_search_match(
                &matches,
                AltScreenSearchSelectionMode::Next,
                -1,
                None,
                0,
                false
            )
            .index,
            Some(0)
        );
        assert_eq!(
            select_alt_screen_search_match(
                &matches,
                AltScreenSearchSelectionMode::Previous,
                -1,
                None,
                0,
                false
            )
            .index,
            Some(2)
        );
    }

    #[test]
    fn a_query_selects_the_first_match_at_or_below_the_anchor() {
        let matches = navigation_matches();
        let row_of = |index: usize| matches[index].segments[0].row;
        for index in 0..matches.len() {
            let selected = select_alt_screen_search_match(
                &matches,
                AltScreenSearchSelectionMode::Query,
                -1,
                None,
                row_of(index),
                false,
            );
            assert_eq!(selected.index, Some(index));
        }
        // Past the last match the search wraps to the first.
        assert_eq!(
            select_alt_screen_search_match(
                &matches,
                AltScreenSearchSelectionMode::Query,
                -1,
                None,
                100,
                false
            )
            .index,
            Some(0)
        );
        // Between two matches the lower one is selected.
        assert_eq!(
            select_alt_screen_search_match(
                &matches,
                AltScreenSearchSelectionMode::Query,
                -1,
                None,
                5,
                false
            )
            .index,
            Some(1)
        );
    }

    #[test]
    fn a_corpus_change_recovers_the_selection_by_key() {
        let matches = navigation_matches();
        let key = get_alt_screen_search_match_key(&matches[1]);
        let selected = select_alt_screen_search_match(
            &matches,
            AltScreenSearchSelectionMode::Retain,
            2,
            Some(&key),
            0,
            true,
        );
        assert_eq!(selected.index, Some(1));
        assert_eq!(selected.key.as_deref(), Some(key.as_str()));
        // A key that no longer exists falls back to the clamped previous index, as `Math.min` does.
        let selected = select_alt_screen_search_match(
            &matches,
            AltScreenSearchSelectionMode::Retain,
            2,
            Some("9:9:9:9"),
            0,
            true,
        );
        assert_eq!(selected.index, Some(2));
        let selected = select_alt_screen_search_match(
            &matches,
            AltScreenSearchSelectionMode::Retain,
            -1,
            Some("9:9:9:9"),
            0,
            true,
        );
        assert_eq!(selected.index, Some(0));
    }

    #[test]
    fn retaining_keeps_the_index_and_clamps_it() {
        let matches = navigation_matches();
        assert_eq!(
            select_alt_screen_search_match(
                &matches,
                AltScreenSearchSelectionMode::Retain,
                1,
                None,
                0,
                false
            )
            .index,
            Some(1)
        );
        assert_eq!(
            select_alt_screen_search_match(
                &matches,
                AltScreenSearchSelectionMode::Retain,
                99,
                None,
                0,
                false
            )
            .index,
            Some(2)
        );
        assert_eq!(
            select_alt_screen_search_match(
                &matches,
                AltScreenSearchSelectionMode::Retain,
                -1,
                None,
                0,
                false
            )
            .index,
            Some(0)
        );
    }

    #[test]
    fn an_empty_match_list_selects_nothing() {
        let selected = select_alt_screen_search_match(
            &[],
            AltScreenSearchSelectionMode::Next,
            -1,
            None,
            0,
            true,
        );
        assert_eq!(selected, AltScreenSearchSelection::default());
    }

    fn matches_at(rows: &[usize]) -> Vec<AltScreenSearchMatch> {
        rows.iter()
            .map(|row| AltScreenSearchMatch {
                segments: vec![AltScreenSearchSegment {
                    row: *row,
                    start_col: 0,
                    end_col: 2,
                }],
            })
            .collect()
    }

    #[test]
    fn revealing_an_offscreen_match_scrolls_a_third_of_a_viewport_above_it() {
        let matches = matches_at(&[40]);
        assert_eq!(reveal_alt_screen_search_match(&matches, Some(0), 0, 30), 30);
        // Already visible: no scroll.
        assert_eq!(
            reveal_alt_screen_search_match(&matches, Some(0), 30, 30),
            30
        );
        // The match's last row is below the viewport bottom, so it scrolls too.
        assert_eq!(reveal_alt_screen_search_match(&matches, Some(0), 0, 10), 37);
        // Above the viewport top scrolls to the context above it, clamped at zero.
        assert_eq!(
            reveal_alt_screen_search_match(&matches, Some(0), 60, 10),
            37
        );
        assert_eq!(
            reveal_alt_screen_search_match(&matches_at(&[1]), Some(0), 60, 10),
            0
        );
        // Without a viewport or a selection there is nothing to reveal.
        assert_eq!(reveal_alt_screen_search_match(&matches, Some(0), 5, 0), 5);
        assert_eq!(reveal_alt_screen_search_match(&matches, None, 5, 10), 5);
        assert_eq!(reveal_alt_screen_search_match(&matches, Some(9), 5, 10), 5);
    }

    /// The default match styles, so the tests compare the bytes the component really emits.
    fn match_style() -> Painter {
        Rc::new(|text| format!("\x1b[4m{text}\x1b[24m"))
    }

    fn current_match_style() -> Painter {
        Rc::new(|text| format!("\x1b[1;7m{text}\x1b[22;27m"))
    }

    #[test]
    fn highlighting_keeps_the_styling_inside_the_match() {
        let line = "\x1b[31mabc\x1b[39mdef";
        let highlighted = highlight_search_line(
            line,
            &mut [AltScreenSearchHighlightRange {
                start_col: 1,
                end_col: 5,
                current: false,
            }],
            &match_style(),
            &current_match_style(),
        );
        // The red open code is carried into the match, each plain run between codes is wrapped on
        // its own, and the carried red state is reopened after the reset so the tail keeps it.
        assert_eq!(
            highlighted,
            "\x1b[31ma\x1b[31m\x1b[4mbc\x1b[24m\x1b[39m\x1b[4mde\x1b[24m\x1b[31m\x1b[39mf"
        );
    }

    #[test]
    fn highlighting_a_current_match_uses_the_other_style() {
        let highlighted = highlight_search_line(
            "abcdef",
            &mut [AltScreenSearchHighlightRange {
                start_col: 2,
                end_col: 4,
                current: true,
            }],
            &match_style(),
            &current_match_style(),
        );
        assert_eq!(highlighted, "ab\x1b[1;7mcd\x1b[22;27mef");
    }

    #[test]
    fn highlighting_a_whole_styled_run_keeps_its_codes() {
        let highlighted = highlight_search_line(
            "\x1b[31mabc\x1b[39mdef",
            &mut [AltScreenSearchHighlightRange {
                start_col: 0,
                end_col: 3,
                current: false,
            }],
            &match_style(),
            &current_match_style(),
        );
        // The reset that closes the red run is outside the match, so it stays after the highlight.
        assert_eq!(highlighted, "\x1b[31m\x1b[4mabc\x1b[24m\x1b[31m\x1b[39mdef");
    }

    #[test]
    fn several_ranges_apply_from_the_right() {
        let highlighted = highlight_search_line(
            "one two one",
            &mut [
                AltScreenSearchHighlightRange {
                    start_col: 0,
                    end_col: 3,
                    current: false,
                },
                AltScreenSearchHighlightRange {
                    start_col: 8,
                    end_col: 11,
                    current: true,
                },
            ],
            &match_style(),
            &current_match_style(),
        );
        // The ranges are applied right to left. The styles here are zero-width, so the earlier range
        // still lands on its own cells; a non-zero-width style would shift them, which is why search
        // styles must not occupy cells. The tail is cut where the second highlight ended, exactly as
        // the original's `applySearchHighlights` does.
        assert_eq!(highlighted, "\x1b[4mone\x1b[24m two \x1b[1;7mone");
    }

    #[test]
    fn a_range_past_the_end_is_clamped_to_the_line() {
        let highlighted = highlight_search_line(
            "ab",
            &mut [AltScreenSearchHighlightRange {
                start_col: 1,
                end_col: 40,
                current: false,
            }],
            &match_style(),
            &current_match_style(),
        );
        assert_eq!(highlighted, "a\x1b[4mb\x1b[24m");
        // A range entirely past the end leaves the line untouched.
        assert_eq!(
            highlight_search_line(
                "ab",
                &mut [AltScreenSearchHighlightRange {
                    start_col: 5,
                    end_col: 9,
                    current: false,
                }],
                &match_style(),
                &current_match_style(),
            ),
            "ab"
        );
    }

    #[test]
    fn highlighting_a_cjk_run_keeps_the_whole_cluster() {
        let highlighted = highlight_search_line(
            "日本語 テスト",
            &mut [AltScreenSearchHighlightRange {
                start_col: 7,
                end_col: 13,
                current: true,
            }],
            &match_style(),
            &current_match_style(),
        );
        assert_eq!(highlighted, "日本語 \x1b[1;7mテスト\x1b[22;27m");
    }

    #[test]
    fn key_labels_are_title_cased_and_alt_is_option_on_macos() {
        assert_eq!(format_key_for(None, false), "Unbound");
        assert_eq!(format_key_for(Some("shift+enter"), false), "Shift+Enter");
        assert_eq!(format_key_for(Some("ctrl+g"), false), "Ctrl+G");
        assert_eq!(format_key_for(Some("alt+enter"), false), "Alt+Enter");
        assert_eq!(format_key_for(Some("alt+enter"), true), "Option+Enter");
        assert_eq!(format_key_for(Some("shift+alt+x"), true), "Shift+Option+X");
    }

    fn search_box() -> AltScreenSearchComponent {
        AltScreenSearchComponent::new(
            Box::new(|_query| {}),
            Rc::new(|text, _hovered| text.to_string()),
        )
    }

    /// Zero-width hover styling: reverse video, so the box keeps its width.
    fn hover_style() -> NavigationButtonStyle {
        Rc::new(|text, hovered| {
            if hovered {
                format!("\x1b[7m{text}\x1b[27m")
            } else {
                text.to_string()
            }
        })
    }

    #[test]
    fn an_empty_query_renders_the_input_without_a_result() {
        let component = search_box();
        let rendered = component.render(40);
        assert_eq!(rendered.len(), 3);
        assert!(rendered[0].starts_with('┌'));
        // The placeholder is painted between the fake-cursor markers, so its text is split by them.
        let plain = rendered[1]
            .replace(crate::component::FAKE_CURSOR_START, "")
            .replace(crate::component::FAKE_CURSOR_END, "")
            .replace("\x1b[2m", "")
            .replace("\x1b[22m", "");
        assert!(plain.contains("Find in transcript"), "line {rendered:?}");
        assert!(!rendered[1].contains("No matches"));
        // Every row is exactly the requested width.
        for line in &rendered {
            assert_eq!(visible_width(line), 40, "line {line:?}");
        }
    }

    #[test]
    fn a_query_without_matches_says_so_and_with_matches_counts() {
        let mut component = search_box();
        component.handle_input("fox");
        component.set_result(-1, 0);
        assert!(component.render(40)[1].contains("No matches"));
        component.set_result(0, 3);
        assert!(component.render(40)[1].contains("1/3"));
        component.set_result(2, 3);
        assert!(component.render(40)[1].contains("3/3"));
    }

    #[test]
    fn a_one_column_box_is_just_the_borders() {
        assert_eq!(
            search_box().render(1),
            vec!["┌".to_string(), "│".to_string(), "└".to_string()]
        );
    }

    #[test]
    fn narrow_boxes_drop_the_button_labels_and_then_the_buttons() {
        let button_label = "↑ Shift+Enter · ↓ Enter";
        let wide = search_box().render(40)[2].clone();
        assert!(wide.contains(button_label), "line {wide:?}");
        assert_eq!(visible_width(&wide), 40);

        // Short enough for the arrows but not for the labels.
        let narrow = search_box().render(12)[2].clone();
        assert!(
            narrow.contains('↑') && narrow.contains('↓'),
            "line {narrow:?}"
        );
        assert!(!narrow.contains("Shift+Enter"), "line {narrow:?}");

        // Too narrow even for arrows: no buttons, and the rule spans the box.
        let tiny = search_box().render(6)[2].clone();
        assert!(!tiny.contains('↑'), "line {tiny:?}");
        assert_eq!(visible_width(&tiny), 6);
    }

    #[test]
    fn the_button_hit_boxes_follow_the_rendered_buttons() {
        let component = search_box();
        component.render(40);
        // The buttons sit on the bottom row; the row above them only holds content.
        assert_eq!(component.navigation_direction_at(1, 5), None);
        let mut previous = None;
        let mut next = None;
        for column in 0..40 {
            match component.navigation_direction_at(2, column) {
                Some(-1) => previous = Some(column),
                Some(1) => next = Some(column),
                _ => {}
            }
        }
        assert!(previous.is_some(), "previous button has a hit box");
        assert!(next.is_some(), "next button has a hit box");
        assert!(previous.unwrap() < next.unwrap());

        // An unrendered button has no hit box at all.
        let narrow = search_box();
        narrow.render(6);
        assert_eq!(narrow.navigation_direction_at(2, 3), None);
    }

    #[test]
    fn a_hovered_button_is_painted_differently() {
        let mut component = AltScreenSearchComponent::new(Box::new(|_query| {}), hover_style());
        component.render(40);
        assert!(!component.render(40)[2].contains("\x1b[7m"));
        component.set_hovered_navigation_direction(Some(1));
        let rendered = component.render(40)[2].clone();
        // Only the next button is styled, and the styling sits inside the label, before the rule.
        assert!(
            rendered.contains("\x1b[7m↓ Enter\x1b[27m"),
            "line {rendered:?}"
        );
        assert_eq!(rendered.matches("\x1b[7m").count(), 1);
        assert!(!rendered.contains("\x1b[7m↑"), "line {rendered:?}");
        // The hover marker is styling, not text, so the box keeps its width.
        assert_eq!(visible_width(&rendered), 40);
    }

    #[test]
    fn hover_changes_are_reported_once() {
        let mut component = search_box();
        assert!(component.set_hovered_navigation_direction(Some(-1)));
        assert!(!component.set_hovered_navigation_direction(Some(-1)));
        assert!(component.set_hovered_navigation_direction(Some(1)));
        assert!(component.set_hovered_navigation_direction(None));
        assert!(!component.set_hovered_navigation_direction(None));
    }

    #[test]
    fn query_changes_are_reported_and_focus_reaches_the_input() {
        let queries = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorded = std::rc::Rc::clone(&queries);
        let mut component = AltScreenSearchComponent::new(
            Box::new(move |query| recorded.borrow_mut().push(query.to_string())),
            Rc::new(|text, _hovered| text.to_string()),
        );
        component.handle_input("a");
        component.handle_input("b");
        // Control input that does not change the value reports nothing.
        component.handle_input("\x1b[D");
        assert_eq!(*queries.borrow(), vec!["a".to_string(), "ab".to_string()]);

        component.set_focused(true);
        assert!(component.is_focused());
        assert!(component.is_focusable());
        assert!(component.render(30)[1].contains(crate::component::CURSOR_MARKER));
        component.set_focused(false);
        assert!(!component.render(30)[1].contains(crate::component::CURSOR_MARKER));
    }
}
