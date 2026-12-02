// Terminal cell width of text, matching packages/tui/src/utils.ts `visibleWidth` exactly.
//
// The original has three behaviours that must be reproduced rather than approximated:
//
//   * A fast path measures printable ASCII, tabs and escape sequences without segmenting.
//   * Non-ASCII text is split into grapheme clusters and each cluster is measured, with a cheap
//     single-character path that consults a cache.
//   * Clusters are summed, so a wide character that does not fit is still counted, and the caller
//     is responsible for truncation.
//
// Widths come from tables generated out of the same engine the original runs on (see
// tools/gen-unicode-tables.mjs), so classification cannot drift with a Rust crate's Unicode version.

use crate::ansi::ansi_code_len;
use crate::unicode::tables;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::OnceLock;
use unicode_segmentation::UnicodeSegmentation;

/// Maximum number of non-ASCII strings remembered by `visible_width`.
const WIDTH_CACHE_SIZE: usize = 512;

fn width_cache() -> &'static Mutex<HashMap<String, usize>> {
    static CACHE: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Whether every byte is printable ASCII (0x20..=0x7e).
pub fn is_printable_ascii(text: &str) -> bool {
    text.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

/// Binary search over a sorted list of inclusive code point ranges.
fn in_ranges(table: &[(u32, u32)], cp: u32) -> bool {
    let mut low = 0usize;
    let mut high = table.len();
    while low < high {
        let mid = (low + high) / 2;
        let (start, end) = table[mid];
        if cp < start {
            high = mid;
        } else if cp > end {
            low = mid + 1;
        } else {
            return true;
        }
    }
    false
}

fn is_zero_width(cp: u32) -> bool {
    in_ranges(tables::ZERO_WIDTH, cp)
}

fn is_leading_non_printing(cp: u32) -> bool {
    in_ranges(tables::LEADING_NON_PRINTING, cp)
}

fn is_non_printing_char(cp: u32) -> bool {
    in_ranges(tables::NON_PRINTING_CHAR, cp)
}

fn is_mark_char(cp: u32) -> bool {
    in_ranges(tables::MARK_CHAR, cp)
}

fn is_terminal_spacing_mark(cp: u32) -> bool {
    in_ranges(tables::TERMINAL_SPACING_MARK, cp)
}

/// `eastAsianWidth(cp)`: 2 for East Asian Wide and Fullwidth, else 1.
fn east_asian_width(cp: u32) -> usize {
    if in_ranges(tables::EAST_ASIAN_WIDE, cp) {
        2
    } else {
        1
    }
}

/// Cheap pre-filter before the exact emoji test, mirroring `couldBeEmoji`.
fn could_be_emoji(segment: &str) -> bool {
    let Some(cp) = segment.chars().next().map(u32::from) else {
        return false;
    };
    (0x1f000..=0x1fbff).contains(&cp)
        || (0x2300..=0x23ff).contains(&cp)
        || (0x2600..=0x27bf).contains(&cp)
        || (0x2b50..=0x2b55).contains(&cp)
        || segment.contains('\u{FE0F}')
        || segment.chars().count() > 2
}

/// Whether a grapheme cluster is a fully-qualified RGI emoji, which terminals draw two cells wide.
fn is_rgi_emoji(segment: &str) -> bool {
    let mut chars = segment.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if chars.next().is_none() {
        return tables::SINGLE_CODE_POINT_EMOJI
            .binary_search(&first)
            .is_ok();
    }
    tables::MULTI_CODE_POINT_EMOJI
        .binary_search(&segment)
        .is_ok()
}

/// Whether every character in the text is a standalone grapheme unit.
///
/// Standalone units hold no combining marks, joiners, variation selectors, Hangul jamo or
/// surrogates, so no Unicode grapheme rule can join two of them. The original uses this to skip
/// `Intl.Segmenter`, which costs roughly 15x more than the slicing it serves.
fn is_standalone_grapheme_unit(cp: u32) -> bool {
    if (0x20..=0x7e).contains(&cp) {
        return true;
    }
    if (0xa0..=0x2ff).contains(&cp) {
        return cp != 0xad;
    }
    if (0x2010..=0x2bff).contains(&cp) {
        return !((0x2028..=0x202e).contains(&cp)
            || (0x2060..=0x206f).contains(&cp)
            || (0x20d0..=0x20ff).contains(&cp));
    }
    (0x3040..=0x3096).contains(&cp)
        || (0x30a0..=0x30ff).contains(&cp)
        || (0x4e00..=0x9fff).contains(&cp)
        || (0xff01..=0xff60).contains(&cp)
}

fn is_standalone_grapheme_run(text: &str) -> bool {
    text.chars()
        .all(|ch| is_standalone_grapheme_unit(u32::from(ch)))
}

/// Grapheme clusters of a text run without ANSI codes.
///
/// When every character is a standalone unit, each character is its own cluster, which is what the
/// original returns directly instead of segmenting.
pub fn graphemes(text: &str) -> Vec<&str> {
    if is_standalone_grapheme_run(text) {
        // Every character is standalone, so char boundaries are cluster boundaries.
        let mut out = Vec::with_capacity(text.len());
        for (offset, ch) in text.char_indices() {
            out.push(&text[offset..offset + ch.len_utf8()]);
        }
        return out;
    }
    segment_graphemes(text)
}

/// Segment a run that contains complex units into grapheme clusters.
///
/// Unit characters that are standalone with standalone neighbours are their own cluster; only the
/// stretches between such units go through the segmenter, and cutting there is safe because both
/// edges are cluster boundaries.
fn segment_graphemes(text: &str) -> Vec<&str> {
    let boundaries: Vec<usize> = text.char_indices().map(|(offset, _)| offset).collect();
    let unit_at = |index: isize| -> bool {
        if index < 0 || index as usize >= boundaries.len() {
            return true;
        }
        is_standalone_grapheme_unit(u32::from(
            text[boundaries[index as usize]..].chars().next().unwrap(),
        ))
    };

    let mut out = Vec::new();
    let mut complex_start: Option<usize> = None;
    for index in 0..boundaries.len() {
        let start = boundaries[index];
        let end = boundaries.get(index + 1).copied().unwrap_or(text.len());
        if unit_at(index as isize) && unit_at(index as isize - 1) && unit_at(index as isize + 1) {
            if let Some(from) = complex_start.take() {
                out.extend(UnicodeSegmentation::graphemes(&text[from..start], true));
            }
            out.push(&text[start..end]);
        } else if complex_start.is_none() {
            complex_start = Some(start);
        }
    }
    if let Some(from) = complex_start {
        out.extend(UnicodeSegmentation::graphemes(&text[from..], true));
    }
    out
}

/// Width of one grapheme cluster, mirroring `graphemeWidth`/`clusterWidth`.
pub fn grapheme_width(segment: &str) -> usize {
    let mut chars = segment.chars();
    let Some(first) = chars.next() else {
        return 0;
    };
    if chars.next().is_none() {
        let cp = u32::from(first);
        if (0x20..=0x7e).contains(&cp) {
            return 1;
        }
        if cp == 0x09 {
            return 3;
        }
    }
    cluster_width(segment)
}

fn cluster_width(segment: &str) -> usize {
    // Some marks occupy cells even without a base character.
    if segment
        .chars()
        .all(|ch| is_terminal_spacing_mark(u32::from(ch)))
    {
        return segment.chars().count();
    }

    if segment.chars().all(|ch| is_zero_width(u32::from(ch))) {
        return 0;
    }

    if could_be_emoji(segment) && is_rgi_emoji(segment) {
        return 2;
    }

    // Strip leading non-printing characters to reach the base. A slice is enough: the width only
    // reads the characters, so copying the cluster would allocate once per cluster measured.
    let base: &str = {
        let mut start = 0;
        for (offset, ch) in segment.char_indices() {
            if is_leading_non_printing(u32::from(ch)) {
                start = offset + ch.len_utf8();
            } else {
                break;
            }
        }
        &segment[start..]
    };
    let Some(cp) = base.chars().next().map(u32::from) else {
        return 0;
    };

    // Regional indicators are drawn full width even when isolated during streaming.
    if (0x1f1e6..=0x1f1ff).contains(&cp) {
        return 2;
    }

    let mut width = east_asian_width(cp);

    // Count trailing visible code points that terminals allocate cells for: Indic consonants after
    // marks, halfwidth/fullwidth forms, and Thai/Lao AM vowels.
    let mut follows_mark = false;
    for ch in base.chars().skip(1) {
        let cp = u32::from(ch);
        if is_terminal_spacing_mark(cp) {
            width += 1;
            follows_mark = false;
        } else if is_mark_char(cp) {
            follows_mark = true;
        } else if !is_non_printing_char(cp) {
            if follows_mark || (0xff00..=0xffef).contains(&cp) {
                width += east_asian_width(cp);
            } else if cp == 0x0e33 || cp == 0x0eb3 {
                width += 1;
            }
            follows_mark = false;
        }
    }

    width
}

/// Width of a string of printable ASCII, tabs and escape sequences, or `None` when it holds
/// anything else. Matches `visibleWidth` for those strings without allocating.
fn ascii_visible_width(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut width = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            byte if (0x20..=0x7e).contains(&byte) => {
                width += 1;
                i += 1;
            }
            0x09 => {
                width += 3;
                i += 1;
            }
            0x1b => {
                let len = ansi_code_len(bytes, i);
                if len == 0 {
                    return None;
                }
                i += len;
            }
            _ => return None,
        }
    }
    Some(width)
}

/// Visible width of a string in terminal columns.
///
/// Tabs count as three columns, matching the layout the original produces after it expands them.
pub fn visible_width(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    if let Some(width) = ascii_visible_width(text) {
        return width;
    }

    if let Ok(cache) = width_cache().lock() {
        if let Some(width) = cache.get(text) {
            return *width;
        }
    }

    let clean = if text.contains('\t') {
        text.replace('\t', "   ")
    } else {
        text.to_string()
    };
    let clean = if clean.contains('\x1b') {
        crate::ansi::strip_terminal_sequences(&clean)
    } else {
        clean
    };

    let width: usize = graphemes(&clean).into_iter().map(grapheme_width).sum();

    if let Ok(mut cache) = width_cache().lock() {
        if cache.len() >= WIDTH_CACHE_SIZE {
            // Evict the oldest entry, matching the Map-based FIFO in the original.
            if let Some(key) = cache.keys().next().cloned() {
                cache.remove(&key);
            }
        }
        cache.insert(text.to_string(), width);
    }

    width
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_is_one_cell_per_character() {
        assert_eq!(visible_width("hello"), 5);
        assert_eq!(visible_width(""), 0);
    }

    #[test]
    fn tabs_are_three_cells() {
        assert_eq!(visible_width("\t"), 3);
        assert_eq!(visible_width("a\tb"), 5);
    }

    #[test]
    fn escape_sequences_are_zero_cells() {
        assert_eq!(visible_width("\x1b[31mred\x1b[0m"), 3);
        assert_eq!(
            visible_width("\x1b]8;;http://example.test\x07x\x1b]8;;\x07"),
            1
        );
        assert_eq!(visible_width("\x1b_pi:c\x07"), 0);
    }

    #[test]
    fn cjk_is_two_cells() {
        assert_eq!(visible_width("日本語"), 6);
        assert_eq!(visible_width("ｱ"), 1);
        assert_eq!(visible_width("Ａ"), 2);
    }

    #[test]
    fn combining_marks_add_nothing() {
        assert_eq!(visible_width("e\u{301}"), 1);
    }

    #[test]
    fn emoji_are_two_cells() {
        assert_eq!(visible_width("😀"), 2);
        assert_eq!(visible_width("👨\u{200d}👩\u{200d}👧"), 2);
        assert_eq!(visible_width("🇩🇪"), 2);
    }

    #[test]
    fn zwj_sequence_is_one_cluster() {
        assert_eq!(graphemes("👨\u{200d}👩\u{200d}👧").len(), 1);
    }

    #[test]
    fn standalone_run_splits_per_character() {
        assert_eq!(graphemes("日本語").len(), 3);
        assert_eq!(graphemes("abc").len(), 3);
    }

    #[test]
    fn mixed_run_keeps_marks_attached() {
        let segments = graphemes("a日e\u{301}b");
        assert_eq!(segments, vec!["a", "日", "e\u{301}", "b"]);
    }

    #[test]
    fn lone_escape_counts_as_visible_text() {
        // A bare ESC is not a sequence, so it falls through to the grapheme path where it is zero
        // width as a Control character.
        assert_eq!(visible_width("a\x1bZ"), 2);
    }
}
