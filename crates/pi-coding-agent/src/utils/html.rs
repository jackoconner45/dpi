// HTML entity decoding, for the highlighter's rendered spans.
//
// `utils/html.ts` decodes the five named entities a highlighter emits plus numeric references, and
// nothing else: it is not an HTML parser and does not consult the full entity table. A string
// scanner that has to know how far a match extends needs the second function, which reports both the
// decoded text and how much of the input it consumed.
//
// ## The one deviation
//
// JavaScript's `String.fromCodePoint` accepts a surrogate code point (`0xD800`-`0xDFFF`) and produces
// a lone surrogate, which is a string with no valid UTF-8 encoding. Rust's `char` cannot represent
// one, so a numeric reference to a surrogate decodes to `None` here - the same answer an
// out-of-range reference gives. Nothing that reaches a decoded entity is a lone surrogate, so this is
// not observable through any ported caller.

/// A decoded entity: what it stands for, and how many bytes of the input it occupied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedHtmlEntity {
    /// The decoded text.
    pub text: String,
    /// The byte length of the whole `&...;` reference.
    pub length: usize,
}

/// The longest entity body the scanner will consider: `&#x...;` plus a little slack.
///
/// The original's limit is a 16-code-unit distance from `&` to `;`, which for an ASCII entity body is
/// the same as this byte count.
const MAX_ENTITY_DISTANCE: usize = 16;

/// Decodes one entity body, the text between `&` and `;`.
///
/// Numeric references use `Number.parseInt(..., ra_radix)`, so a body with no digits at all, or one
/// whose digits do not start the body, decodes to nothing.
#[must_use]
pub fn decode_html_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => return Some("&".to_owned()),
        "lt" => return Some("<".to_owned()),
        "gt" => return Some(">".to_owned()),
        "quot" => return Some("\"".to_owned()),
        "apos" => return Some("'".to_owned()),
        _ => {}
    }

    // `#x`/`#X` introduces a hex reference and a bare `#` a decimal one; no `#` means not numeric.
    let body = entity.strip_prefix('#')?;
    let (digits, radix) = match body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
        Some(hex) => (hex, 16),
        None => (body, 10),
    };

    decode_code_point(parse_int_prefix(digits, radix)?)
}

/// `Number.parseInt(text, radix)`: leading whitespace and a sign are allowed, parsing stops at the
/// first character that is not a digit of that radix, and no digits at all is `NaN`.
fn parse_int_prefix(text: &str, radix: u32) -> Option<u32> {
    let trimmed = text.trim_start();
    let (negative, rest) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let mut value: u32 = 0;
    let mut any = false;
    for character in rest.chars() {
        let Some(digit) = character.to_digit(radix) else {
            break;
        };
        any = true;
        // `parseInt` saturates to Infinity far past any code point; clamping here keeps the range
        // check below meaningful without an arbitrary-precision parse.
        value = value.saturating_mul(radix).saturating_add(digit);
    }
    if !any {
        return None;
    }
    // `-0` is a code point (zero); any other negative number is out of range.
    if negative && value != 0 {
        return None;
    }
    Some(value)
}

/// A code point as text, when it is one Rust can represent.
fn decode_code_point(code_point: u32) -> Option<String> {
    if code_point > 0x10_ffff {
        return None;
    }
    char::from_u32(code_point).map(String::from)
}

/// Decodes the entity that starts at `index`, which must be the `&`.
///
/// `index` is a byte offset. The length the result reports is the byte length of the reference, which
/// equals the original's code-unit length because a reference the decoder accepts is ASCII.
#[must_use]
pub fn decode_html_entity_at(html: &str, index: usize) -> Option<DecodedHtmlEntity> {
    let bytes = html.as_bytes();
    if bytes.get(index) != Some(&b'&') {
        return None;
    }
    let rest = &html[index + 1..];
    let semicolon = rest.find(';')?;
    if semicolon > MAX_ENTITY_DISTANCE {
        return None;
    }
    let text = decode_html_entity(&rest[..semicolon])?;
    Some(DecodedHtmlEntity {
        text,
        length: semicolon + 2,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_five_named_entities_decode() {
        assert_eq!(decode_html_entity("amp").as_deref(), Some("&"));
        assert_eq!(decode_html_entity("apos").as_deref(), Some("'"));
        assert_eq!(decode_html_entity("nbsp"), None);
    }

    #[test]
    fn numeric_references_use_their_radix() {
        assert_eq!(decode_html_entity("#65").as_deref(), Some("A"));
        assert_eq!(decode_html_entity("#x41").as_deref(), Some("A"));
        assert_eq!(decode_html_entity("#X41").as_deref(), Some("A"));
        assert_eq!(decode_html_entity("#xg").as_deref(), None);
    }

    #[test]
    fn a_reference_at_an_index_reports_its_length() {
        let html = "a&amp;b";
        let decoded = decode_html_entity_at(html, 1).expect("&amp; is an entity");
        assert_eq!(decoded.text, "&");
        assert_eq!(decoded.length, 5);
        assert_eq!(&html[1 + decoded.length..], "b");
    }

    #[test]
    fn a_long_or_unterminated_reference_is_not_one() {
        assert_eq!(decode_html_entity_at("&thisiswaytoolong;", 0), None);
        assert_eq!(decode_html_entity_at("&amp", 0), None);
    }
}
