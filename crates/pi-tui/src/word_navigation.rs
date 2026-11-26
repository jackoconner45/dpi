// Word navigation, ported from word-navigation.ts.
//
// The editor moves the cursor by "word" using ICU's word segmentation, which is not the same as
// splitting on whitespace: `foo_bar.baz`, `don't` and `3.14` are each a single word, while CJK runs
// split at script boundaries. `unicode-segmentation` implements the same UAX #29 rules, so it
// provides the boundaries; the "word-like" distinction is recovered from the segment text.

use crate::transform::is_punctuation_char;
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

/// Split text into word-boundary segments over a byte range of the original string.
fn segments_in(text: &str, range: Range<usize>) -> Vec<(WordSegment, usize)> {
    let slice = &text[range];
    let mut result = Vec::new();
    let mut offset = 0usize;
    for segment in slice.split_word_bounds() {
        if segment.is_empty() {
            continue;
        }
        result.push((
            WordSegment {
                text: segment.to_string(),
                is_word_like: is_word_like(segment),
            },
            offset,
        ));
        offset += segment.len();
    }
    result
}

/// Options for word navigation.
///
/// The editor passes a custom segmenter so paste markers such as `[paste #1 +12 lines]` move and
/// delete as one unit instead of being split at their spaces.
pub struct WordNavigationOptions<'a> {
    /// Custom segmenter returning word segments for the text.
    pub segment: Option<Box<dyn Fn(&str) -> Vec<WordSegment> + 'a>>,
    /// Predicate marking segments that must be treated as single units.
    pub is_atomic_segment: Option<Box<dyn Fn(&str) -> bool + 'a>>,
}

impl Default for WordNavigationOptions<'_> {
    fn default() -> Self {
        Self {
            segment: None,
            is_atomic_segment: None,
        }
    }
}

/// Whether a character is whitespace, matching the original's `/\s/`.
fn is_whitespace(text: &str) -> bool {
    text.chars().all(char::is_whitespace) && !text.is_empty()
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
        None => segments_in(text, 0..cursor)
            .into_iter()
            .map(|(segment, _)| segment)
            .collect(),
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
        new_cursor -= segments.pop().map(|segment| segment.text.len()).unwrap_or(0);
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
            .filter(|(_, ch)| is_punctuation_char(*ch))
            .last();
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
            new_cursor -= segments.pop().map(|segment| segment.text.len()).unwrap_or(0);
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
        None => segments_in(text, cursor..text.len())
            .into_iter()
            .map(|(segment, _)| segment)
            .collect(),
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
    fn backward_stops_after_underscore_inside_a_word() {
        // ICU treats `foo_bar` as one word; the punctuation boundary still splits the move.
        assert_eq!(backward("foo_bar", 7), 4);
    }

    #[test]
    fn names_with_apostrophes_are_one_word() {
        assert_eq!(backward("don't stop", 10), 6);
        assert_eq!(forward("don't stop", 0), 7);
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
