// The JavaScript string semantics Chord's ordering depends on.
//
// Every sort in the original compares strings with `<`, which orders by UTF-16 code unit, not by code
// point: a character above U+FFFF is a surrogate pair starting at 0xD800, so it sorts *before*
// U+E000..U+FFFF, while Rust's byte order puts it after. A fingerprint whose keys sort differently is
// a different hash, so this comparison is what the sorts use.
//
// The rest of the original's string semantics that Chord leans on are not here: `JSON.stringify`'s
// escaping and `Number.prototype.toString` live in `pi_schema`, which is where the schema package's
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
}
