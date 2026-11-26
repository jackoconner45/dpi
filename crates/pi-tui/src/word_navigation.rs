// Word navigation, ported from word-navigation.ts.
//
// The editor moves the cursor by "word" using ICU's word segmentation, which is not the same as
// splitting on whitespace: `foo_bar.baz`, `don't` and `3.14` are each a single word, while CJK runs
// split at script boundaries. `unicode-segmentation` implements the same UAX #29 rules, so it
// provides the boundaries; the "word-like" distinction is recovered from the segment text.

use crate::transform::{is_punctuation_char, is_whitespace_char};
use crate::unicode::tables;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// A word-boundary segment and whether it counts as a word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordSegment {
    pub text: String,
    pub is_word_like: bool,
}

/// Whether a segment consists of letters, digits, or combining marks, which is what ICU reports as
/// `isWordLike`.
///
/// UAX #29 also returns non-word segments for spaces and standalone punctuation, so a segment that
/// carries any alphanumeric character is word-like and everything else is not.
fn is_word_like(segment: &str) -> bool {
    segment.chars().any(char::is_alphanumeric)
}

/// Which CJK script a character belongs to, for regrouping into ICU-style word runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CjkScript {
    Han,
    Hiragana,
    Katakana,
    Hangul,
    Bopomofo,
}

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

/// The CJK script of a character, if it belongs to one.
pub fn cjk_script(ch: char) -> Option<CjkScript> {
    let cp = u32::from(ch);
    if in_ranges(tables::SCRIPT_HAN, cp) {
        Some(CjkScript::Han)
    } else if in_ranges(tables::SCRIPT_HIRAGANA, cp) {
        Some(CjkScript::Hiragana)
    } else if in_ranges(tables::SCRIPT_KATAKANA, cp) {
        Some(CjkScript::Katakana)
    } else if in_ranges(tables::SCRIPT_HANGUL, cp) {
        Some(CjkScript::Hangul)
    } else if in_ranges(tables::SCRIPT_BOPOMOFO, cp) {
        Some(CjkScript::Bopomofo)
    } else {
        None
    }
}

/// Merge consecutive word segments that belong to the same CJK script.
///
/// `unicode-segmentation` follows UAX #29, which gives every ideograph its own word; ICU instead
/// groups a run of same-script characters, so 「日本語のテキスト」 is three words (`日本語`, `の`,
/// `テキスト`) rather than eight. Regrouping by script reproduces that. The original's editor
/// depends on it: without the regrouping, Ctrl+Left in Japanese text moves one character at a time.
fn regroup_cjk_runs(segments: Vec<WordSegment>) -> Vec<WordSegment> {
    let mut result: Vec<WordSegment> = Vec::with_capacity(segments.len());
    for segment in segments {
        let script = {
            let mut scripts = segment.text.chars().map(cjk_script);
            match scripts.next() {
                Some(Some(script)) if scripts.all(|next| next == Some(script)) => Some(script),
                _ => None,
            }
        };
        match (script, result.last()) {
            (Some(script), Some(last))
                if !last.text.is_empty()
                    && last.text.chars().all(|ch| cjk_script(ch) == Some(script))
                    && last.is_word_like
                    && segment.is_word_like =>
            {
                let last = result.last_mut().expect("checked");
                last.text.push_str(&segment.text);
            }
            _ => result.push(segment),
        }
    }
    result
}
///
/// Split text into word-boundary segments, with CJK script runs regrouped as ICU does.
fn segments_in(text: &str, range: Range<usize>) -> Vec<WordSegment> {
    let slice = &text[range];
    slice
        .split_word_bounds()
        .filter(|segment| !segment.is_empty())
        .map(|segment| WordSegment {
            text: segment.to_string(),
            is_word_like: is_word_like(segment),
        })
        .collect()
}

/// A custom word segmenter supplied by the caller.
pub type Segmenter<'a> = Box<dyn Fn(&str) -> Vec<WordSegment> + 'a>;

/// A predicate marking segments that must move and delete as one unit.
pub type AtomicPredicate<'a> = Box<dyn Fn(&str) -> bool + 'a>;

/// Split text into word-boundary segments, with CJK script runs regrouped as ICU does.
///
/// The editor supplies this as its custom segmenter (the original passes `Intl.Segmenter`), which
/// is the only way word movement and paste-marker merging share one segmentation.
pub fn word_segments(text: &str) -> Vec<WordSegment> {
    regroup_cjk_runs(segments_in(text, 0..text.len()))
}

/// Options for word navigation.
///
/// The editor passes a custom segmenter so paste markers such as `[paste #1 +12 lines]` move and
/// delete as one unit instead of being split at their spaces.
#[derive(Default)]
pub struct WordNavigationOptions<'a> {
    /// Custom segmenter returning word segments for the text.
    pub segment: Option<Segmenter<'a>>,
    /// Predicate marking segments that must be treated as single units.
    pub is_atomic_segment: Option<AtomicPredicate<'a>>,
}

/// Whether every character in a segment is whitespace, using ECMAScript's `\s` set.
fn is_whitespace(text: &str) -> bool {
    !text.is_empty() && text.chars().all(is_whitespace_char)
}

/// The cursor position one word backward from `cursor`.
///
/// Trailing whitespace is skipped first, then the cursor stops at the previous word, punctuation
/// run, or atomic segment boundary.
pub fn find_word_backward(text: &str, cursor: usize, options: &WordNavigationOptions<'_>) -> usize {
    if cursor == 0 {
        return 0;
    }
    let cursor = cursor.min(text.len());
    let before = &text[..cursor];

    let segments: Vec<WordSegment> = match &options.segment {
        Some(segment) => segment(before),
        None => regroup_cjk_runs(segments_in(text, 0..cursor)),
    };
    let is_atomic = |segment: &str| {
        options
            .is_atomic_segment
            .as_ref()
            .is_some_and(|predicate| predicate(segment))
    };

    let mut segments = segments;
    let mut new_cursor = cursor;

    // Skip trailing whitespace.
    while let Some(last) = segments.last() {
        if is_atomic(&last.text) || !is_whitespace(&last.text) {
            break;
        }
        new_cursor -= segments
            .pop()
            .map(|segment| segment.text.len())
            .unwrap_or(0);
    }

    let Some(last) = segments.last() else {
        return new_cursor;
    };

    if is_atomic(&last.text) {
        new_cursor -= last.text.len();
    } else if last.is_word_like {
        // Inside a word-like segment, stop after the last ASCII punctuation character so
        // `foo_bar` moves over `bar` first.
        let segment = &last.text;
        let last_punctuation = segment
            .char_indices()
            .rfind(|(_, ch)| is_punctuation_char(*ch));
        match last_punctuation {
            Some((index, ch)) => new_cursor -= segment.len() - (index + ch.len_utf8()),
            None => new_cursor -= segment.len(),
        }
    } else {
        // Skip the whole run of non-word, non-whitespace segments.
        while let Some(segment) = segments.last() {
            if is_atomic(&segment.text) || segment.is_word_like || is_whitespace(&segment.text) {
                break;
            }
            new_cursor -= segments
                .pop()
                .map(|segment| segment.text.len())
                .unwrap_or(0);
        }
    }

    new_cursor
}

/// The cursor position one word forward from `cursor`.
///
/// Leading whitespace is skipped first, then the cursor stops at the next word, punctuation run, or
/// atomic segment boundary.
pub fn find_word_forward(text: &str, cursor: usize, options: &WordNavigationOptions<'_>) -> usize {
    if cursor >= text.len() {
        return text.len();
    }

    let after = &text[cursor..];
    let segments: Vec<WordSegment> = match &options.segment {
        Some(segment) => segment(after),
        None => regroup_cjk_runs(segments_in(text, cursor..text.len())),
    };
    let is_atomic = |segment: &str| {
        options
            .is_atomic_segment
            .as_ref()
            .is_some_and(|predicate| predicate(segment))
    };

    let mut iterator = segments.into_iter();
    let mut next = iterator.next();
    let mut new_cursor = cursor;

    // Skip leading whitespace.
    while let Some(segment) = &next {
        if is_atomic(&segment.text) || !is_whitespace(&segment.text) {
            break;
        }
        new_cursor += segment.text.len();
        next = iterator.next();
    }

    let Some(segment) = next else {
        return new_cursor;
    };

    if is_atomic(&segment.text) {
        new_cursor += segment.text.len();
    } else if segment.is_word_like {
        // Stop at the first punctuation character inside the word, so the next move covers it.
        let first_punctuation = segment
            .text
            .char_indices()
            .find(|(_, ch)| is_punctuation_char(*ch));
        new_cursor += match first_punctuation {
            Some((index, _)) => index,
            None => segment.text.len(),
        };
    } else {
        // Skip the whole run of non-word, non-whitespace segments.
        new_cursor += segment.text.len();
        for segment in iterator {
            if is_atomic(&segment.text) || segment.is_word_like || is_whitespace(&segment.text) {
                break;
            }
            new_cursor += segment.text.len();
        }
    }

    new_cursor
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backward(text: &str, cursor: usize) -> usize {
        find_word_backward(text, cursor, &WordNavigationOptions::default())
    }

    fn forward(text: &str, cursor: usize) -> usize {
        find_word_forward(text, cursor, &WordNavigationOptions::default())
    }

    #[test]
    fn backward_skips_trailing_whitespace() {
        assert_eq!(backward("hello world", 11), 6);
        assert_eq!(backward("hello world   ", 14), 6);
    }

    #[test]
    fn backward_walks_word_by_word() {
        assert_eq!(backward("one two three", 13), 8);
        assert_eq!(backward("one two three", 8), 4);
        assert_eq!(backward("one two three", 4), 0);
    }

    #[test]
    fn underscore_is_not_a_punctuation_boundary() {
        // `_` is absent from the original's PUNCTUATION_REGEX, so `foo_bar` moves as one unit.
        assert_eq!(backward("foo_bar", 7), 0);
        assert_eq!(forward("foo_bar", 0), 7);
    }

    #[test]
    fn apostrophe_is_a_punctuation_boundary() {
        // `'` is in PUNCTUATION_REGEX, so forward stops before it even though ICU calls it one word.
        assert_eq!(forward("don't stop", 0), 3);
        assert_eq!(backward("don't stop", 10), 6);
    }

    #[test]
    fn cjk_script_runs_group_like_icu() {
        // Intl.Segmenter gives three words here (`日本語`, `の`, `テキスト`), one per script run, so
        // forward moves over the 9-byte Han run and backward from the end over the 12-byte Katakana
        // run. The full matrix is asserted by the oracle in tests/fuzzy_oracle.rs.
        assert_eq!(forward("日本語のテキスト", 0), 9);
        assert_eq!(backward("日本語のテキスト", 24), 12);
    }

    #[test]
    fn forward_skips_leading_whitespace() {
        assert_eq!(forward("hello world", 5), 11);
        assert_eq!(forward("hello   world", 5), 13);
    }

    #[test]
    fn forward_stops_at_punctuation() {
        assert_eq!(forward("hello, world", 0), 5);
        assert_eq!(forward("hello, world", 5), 6);
    }

    #[test]
    fn cursors_at_the_edges_do_not_move() {
        assert_eq!(backward("abc", 0), 0);
        assert_eq!(forward("abc", 3), 3);
    }

    #[test]
    fn atomic_segments_move_as_one_unit() {
        let text = "[paste #1 +12 lines] after";
        let options = WordNavigationOptions {
            segment: None,
            is_atomic_segment: Some(Box::new(|segment: &str| segment.starts_with("[paste #"))),
        };
        // A custom segmenter is what the editor supplies; here the boundary run still counts as
        // non-word, so the marker's parts each move separately unless the segmenter merges them.
        let with_segmenter = WordNavigationOptions {
            segment: Some(Box::new(|text: &str| {
                let mut merged = Vec::new();
                let mut rest = text;
                while let Some(start) = rest.find("[paste #") {
                    if start > 0 {
                        merged.push(WordSegment {
                            text: rest[..start].to_string(),
                            is_word_like: is_word_like(&rest[..start]),
                        });
                    }
                    let Some(end) = rest[start..].find(']') else {
                        break;
                    };
                    merged.push(WordSegment {
                        text: rest[start..start + end + 1].to_string(),
                        is_word_like: false,
                    });
                    rest = &rest[start + end + 1..];
                }
                if !rest.is_empty() {
                    merged.push(WordSegment {
                        text: rest.to_string(),
                        is_word_like: is_word_like(rest),
                    });
                }
                merged
            })),
            is_atomic_segment: Some(Box::new(|segment: &str| segment.starts_with("[paste #"))),
        };
        let marker_len = text.find(']').expect("marker end") + 1;
        assert_eq!(
            find_word_forward(text, 0, &with_segmenter),
            marker_len,
            "the pasted marker moves as one unit"
        );
        // Without a merging segmenter the marker is split, as the shared segmenter does.
        let _ = options;
    }
}
