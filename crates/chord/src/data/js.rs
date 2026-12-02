// The JavaScript string semantics Chord's ordering and slicing depend on.
//
// Every sort in the original compares strings with `<`, which orders by UTF-16 code unit, not by code
// point: a character above U+FFFF is a surrogate pair starting at 0xD800, so it sorts *before*
// U+E000..U+FFFF, while Rust's byte order puts it after. A fingerprint whose keys sort differently is
// a different hash, so this comparison is what the sorts use.
//
// `String.prototype.length` and `slice` count UTF-16 code units too, which is a different number from
// a `str`'s character count once a string holds a character above the BMP. A delta op's trim count and
// an append's text are measured that way, so the three helpers below are what the tracker slices with.
//
// The rest of the original's string semantics that Chord leans on are not here: `JSON.stringify`'s
// escaping and `Number.prototype.toString` live in `dpi_schema`, which is where the schema package's
// messages needed them.

use std::cmp::Ordering;

/// Orders two strings as JavaScript's `<` does: by UTF-16 code unit.
pub fn compare_strings(left: &str, right: &str) -> Ordering {
    let mut left_units = left.encode_utf16();
    let mut right_units = right.encode_utf16();
    loop {
        match (left_units.next(), right_units.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(left), Some(right)) => match left.cmp(&right) {
                Ordering::Equal => continue,
                other => return other,
            },
        }
    }
}

/// `text.length`: the number of UTF-16 code units.
///
/// The unit a delta op's trim count and an append's offset are measured in. A `str` cannot hold half a
/// surrogate pair, so a code unit count and a character count differ only by the number of characters
/// above the BMP, which each count as two.
pub fn code_units(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// `text.slice(start, end)`: the code units in `[start, end)` as a string.
///
/// A cut that would split a surrogate pair takes the whole character, so the result is always a valid
/// string. JavaScript would keep the lone surrogate; this is the port's one deliberate divergence, and
/// it is the rule the design states for text: whole code points, never half a pair.
pub fn slice_units(text: &str, start: usize, end: usize) -> String {
    let mut result = String::new();
    let mut at = 0;
    for character in text.chars() {
        let next = at + character.len_utf16();
        // A character inside the window, or straddling its start, is kept whole.
        if next > start && at < end {
            result.push(character);
        }
        at = next;
        if at >= end {
            break;
        }
    }
    result
}

/// Whether `text` begins with `other`, comparing UTF-16 code units.
pub fn starts_with_units(text: &str, other: &str) -> bool {
    code_units(other) <= code_units(text) && slice_units(text, 0, code_units(other)) == other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_by_utf16_code_unit_not_code_point() {
        // U+1F600 is a surrogate pair (D83D DE00), so JavaScript sorts it before U+E000.
        assert_eq!(compare_strings("\u{1F600}", "\u{E000}"), Ordering::Less);
        // Rust's own byte order is the other way round, which is why this exists.
        assert_eq!("\u{1F600}".cmp("\u{E000}"), Ordering::Greater);
    }

    #[test]
    fn agrees_with_byte_order_below_the_bmp() {
        assert_eq!(compare_strings("abc", "abd"), Ordering::Less);
        assert_eq!(compare_strings("abc", "abc"), Ordering::Equal);
        assert_eq!(compare_strings("b", "abc"), Ordering::Greater);
    }

    #[test]
    fn a_character_above_the_bmp_is_two_code_units() {
        assert_eq!(code_units("abc"), 3);
        assert_eq!(code_units("a\u{1F600}b"), 4);
        // Rust's own count is one per character, which is where the two disagree.
        assert_eq!("a\u{1F600}b".chars().count(), 3);
        assert_eq!(code_units(""), 0);
    }

    #[test]
    fn a_slice_counts_code_units_and_never_splits_a_pair() {
        assert_eq!(slice_units("hello world", 6, 11), "world");
        assert_eq!(slice_units("hello", 0, 2), "he");
        assert_eq!(slice_units("hello", 9, 12), "");
        // The pair starts at unit 1 and ends at unit 3; a window that holds only its first unit still
        // yields the whole character.
        assert_eq!(slice_units("a\u{1F600}b", 1, 2), "\u{1F600}");
        // Cut after the pair: three units is `a` plus both halves, so the pair stays and `b` goes.
        assert_eq!(slice_units("a\u{1F600}b", 0, 3), "a\u{1F600}");
        assert_eq!(slice_units("a\u{1F600}b", 3, 4), "b");
    }

    #[test]
    fn a_unit_prefix_agrees_with_a_character_prefix_below_the_bmp() {
        assert!(starts_with_units("hello", "he"));
        assert!(!starts_with_units("hello", "hex"));
        assert!(starts_with_units("\u{1F600}", "\u{1F600}"));
        // `\u{1F600}` is two units, so a one-unit prefix holds the whole character, not nothing.
        assert_eq!(slice_units("\u{1F600}x", 0, 1), "\u{1F600}");
    }
}
