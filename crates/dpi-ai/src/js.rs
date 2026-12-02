// The JavaScript string semantics the original's request path relies on.
//
// Three behaviours differ enough between the two languages to change observable output, so each is
// implemented here rather than reached for through the nearest Rust method:
//
//   * **`String.length` is UTF-16 code units.** `truncateErrorText` caps a body at
//     `MAX_PROVIDER_ERROR_BODY_CHARS` and reports `text.length - maxChars`, and
//     `estimateTextTokens` divides `text.length` by 3.5. `str::chars().count()` would disagree on
//     every astral character (an emoji is one char, two units).
//   * **`text.slice(start, end)` indexes UTF-16 units too**, and can split a surrogate pair. Rust
//     strings cannot hold a lone surrogate, so [`slice_utf16`] keeps whole characters and reports
//     where it stopped; the caller decides whether that matters (for a truncated error body, it
//     does not).
//   * **`String.prototype.trim` uses the ECMAScript whitespace set**, which includes U+FEFF and
//     U+001C-U+001F, and excludes some characters Rust's `char::is_whitespace` accepts (U+0085).
//     A body trimmed differently changes the message a caller sees.

/// `String.length`: UTF-16 code units.
#[must_use]
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Whether `character` is ECMAScript whitespace (`WhiteSpace` or `LineTerminator`).
#[must_use]
pub fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// `String.prototype.trim`.
#[must_use]
pub fn trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// `String.prototype.trimStart`.
#[must_use]
pub fn trim_start(text: &str) -> &str {
    text.trim_start_matches(is_js_whitespace)
}

/// `String.prototype.trimEnd`.
#[must_use]
pub fn trim_end(text: &str) -> &str {
    text.trim_end_matches(is_js_whitespace)
}

/// `text.slice(start, end)` with UTF-16 indices, keeping whole characters.
///
/// A boundary that falls inside a surrogate pair is moved outward to the nearest character edge, so
/// the result is the largest whole-character substring of the JavaScript slice. The returned index is
/// the UTF-16 offset the result ends at, which is what a caller that counts consumed characters
/// needs.
#[must_use]
pub fn slice_utf16(text: &str, start: usize, end: usize) -> (String, usize) {
    let mut result = String::new();
    let mut offset = 0;
    let mut end_offset = 0;
    for character in text.chars() {
        let width = character.len_utf16();
        let next = offset + width;
        // A character straddling `start` is dropped: JavaScript would have kept half of it.
        if next > start && offset >= start && next <= end {
            result.push(character);
            end_offset = next;
        }
        if next > end {
            if end_offset == 0 {
                end_offset = offset;
            }
            break;
        }
        offset = next;
        if next == end {
            end_offset = next;
        }
    }
    (result, end_offset)
}

/// `text.slice(start)` with a UTF-16 index, keeping whole characters.
#[must_use]
pub fn slice_utf16_from(text: &str, start: usize) -> String {
    slice_utf16(text, start, usize::MAX).0
}

/// `String.prototype.replace(/[^a-zA-Z0-9]/g, "")`.
#[must_use]
pub fn retain_ascii_alphanumeric(text: &str) -> String {
    text.chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect()
}

/// `text.startsWith(prefix)`.
#[must_use]
pub fn starts_with(text: &str, prefix: &str) -> bool {
    text.starts_with(prefix)
}

/// `Number(value).toString(36)`, for the hash suffix.
///
/// JavaScript converts a `u32` to base 36 with lowercase digits, which is what
/// [`format_base36`] does. Kept here because it is string semantics, not arithmetic.
#[must_use]
pub fn format_base36(mut value: u32) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_string();
    }
    let mut digits = Vec::new();
    while value > 0 {
        digits.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    digits.reverse();
    String::from_utf8(digits).expect("base-36 digits are ASCII")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_length_counts_astral_characters_twice() {
        assert_eq!(utf16_len("abc"), 3);
        assert_eq!(utf16_len("a🙈b"), 4);
        assert_eq!(utf16_len(""), 0);
    }

    #[test]
    fn trim_matches_the_ecmascript_whitespace_set() {
        assert_eq!(trim("\u{FEFF} x \u{3000}"), "x");
        // U+0085 is whitespace in Rust and not in ECMAScript.
        assert_eq!(trim("\u{0085}x"), "\u{0085}x");
    }

    #[test]
    fn slice_utf16_keeps_whole_characters() {
        // "a🙈b": units [a, hi, lo, b]. Slicing 0..2 would keep half the emoji.
        let (text, end) = slice_utf16("a🙈b", 0, 2);
        assert_eq!(text, "a");
        assert_eq!(end, 1);

        let (text, end) = slice_utf16("a🙈b", 0, 3);
        assert_eq!(text, "a🙈");
        assert_eq!(end, 3);

        let (text, _) = slice_utf16("a🙈b", 1, 4);
        assert_eq!(text, "🙈b");
    }

    #[test]
    fn base36_matches_javascript() {
        assert_eq!(format_base36(0), "0");
        assert_eq!(format_base36(35), "z");
        assert_eq!(format_base36(36), "10");
        assert_eq!(format_base36(u32::MAX), "1z141z3");
    }
}
