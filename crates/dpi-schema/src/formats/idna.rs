// `idn-hostname` and `idn-email`: the IDNA checks TypeBox ports from RFC 5890-5893, plus punycode.
//
// This is the most machinery a format needs, and it is what the original ships: fullwidth mapping, NFC,
// label rules (hyphen placement, the ACE prefix, a leading combining mark), the contextual rules of
// RFC 5892 for the middle dot and the Greek and Hebrew punctuation, the Bidi rule of RFC 5893, and
// punycode decoding for an `xn--` label. It is transcribed from TypeBox so that the answers agree with
// the original's, including where the RFCs leave room.

use crate::unicode::nfc::nfc;

/// `idn-email`: `idn-hostname` rules for the domain part, TypeBox's expression for the local part.
///
/// TypeBox normalizes the whole address to NFC first; the atom characters it allows include everything
/// from U+0080 up, so the local part is checked here as "dot-atom of the allowed ASCII set or non-ASCII".
pub fn is_idn_email(value: &str) -> bool {
    let normalized = nfc(value);
    let Some((local, domain)) = split_at_last_at(&normalized) else {
        return false;
    };
    is_idn_local(local) && is_idn_domain(domain)
}

fn split_at_last_at(value: &str) -> Option<(&str, &str)> {
    if value.starts_with('"') {
        // A quoted local part may contain it; find the closing quote.
        let mut escaped = false;
        for (index, character) in value.char_indices().skip(1) {
            if escaped {
                escaped = false;
                continue;
            }
            match character {
                '\\' => escaped = true,
                '"' => {
                    let rest = &value[index + 1..];
                    return rest
                        .strip_prefix('@')
                        .map(|domain| (&value[..=index], domain));
                }
                _ => {}
            }
        }
        return None;
    }
    let at = value.rfind('@')?;
    Some((&value[..at], &value[at + 1..]))
}

fn is_idn_local(local: &str) -> bool {
    if local.starts_with('"') {
        // `"([^"\\]|\\.)*"`: any content but a bare quote or an unescaped trailing backslash.
        if !local.ends_with('"') || local.len() < 2 {
            return false;
        }
        let inner = &local[1..local.len() - 1];
        let mut escaped = false;
        for character in inner.chars() {
            if escaped {
                escaped = false;
                continue;
            }
            match character {
                '\\' => escaped = true,
                '"' => return false,
                _ => {}
            }
        }
        return !escaped;
    }
    !local.is_empty()
        && local.split('.').all(|atom| {
            !atom.is_empty()
                && atom.chars().all(|character| {
                    character.is_ascii_alphanumeric()
                        || matches!(
                            character,
                            '!' | '#'
                                | '$'
                                | '%'
                                | '&'
                                | '\''
                                | '*'
                                | '+'
                                | '/'
                                | '='
                                | '?'
                                | '^'
                                | '_'
                                | '`'
                                | '{'
                                | '|'
                                | '}'
                                | '~'
                                | '-'
                        )
                        || (character as u32) >= 0x80
                })
        })
}

// TypeBox's domain part: `[\p{L}\p{N}]([\p{L}\p{N}-]{0,62})(?<!-)(\.…)*`, i.e. each label starts with a
// letter or a number, is at most 63 characters, and does not end with a hyphen.
fn is_idn_domain(domain: &str) -> bool {
    if domain.is_empty() {
        return false;
    }
    domain.split('.').all(|label| {
        let mut characters = label.chars();
        let Some(first) = characters.next() else {
            return false;
        };
        // The expression is `[\p{L}\p{N}]([\p{L}\p{N}-]{0,62})(?<!-)`: a label starts with a letter or
        // a number and never a hyphen.
        if !is_letter_or_number(first) {
            return false;
        }
        let bytes: Vec<char> = label.chars().collect();
        if bytes.len() > 63 {
            return false;
        }
        let last = bytes[bytes.len() - 1];
        if last == '-' {
            return false;
        }
        bytes
            .iter()
            .all(|&character| is_letter_or_number(character) || character == '-')
    })
}

fn is_letter_or_number(character: char) -> bool {
    let code = character as u32;
    crate::unicode::is_letter(code) || crate::unicode::in_ranges(crate::unicode::NUMBER, code)
}

/// `idn-hostname`: TypeBox's normalization, then label rules over every label.
pub fn is_idn_hostname(value: &str) -> bool {
    if value.is_empty() || value.contains(' ') {
        return false;
    }
    let normalized = normalize_hostname(value);
    // Length is counted in UTF-16 units in the original (JavaScript's `.length`), which matters only for
    // characters outside the basic plane: an emoji counts as two there and one here.
    if utf16_len(&normalized) > 253 {
        return false;
    }
    let labels: Vec<&str> = normalized.split('.').collect();
    let has_bidi = labels.iter().any(|label| has_bidi_characters(label));
    labels
        .iter()
        .all(|label| is_label(label) && (!has_bidi || satisfies_bidi_rule(label)))
}

/// Length in UTF-16 code units, which is what JavaScript's `.length` reports.
fn utf16_len(value: &str) -> usize {
    value.chars().map(|character| character.len_utf16()).sum()
}

/// The normalization TypeBox applies before splitting into labels.
///
/// Fullwidth forms map to their ASCII equivalents, the text is composed to NFC, the code points IDNA
/// ignores are removed, and the four full-stop variants become `.`.
fn normalize_hostname(value: &str) -> String {
    let mapped: String = value
        .chars()
        .map(|character| {
            let code = character as u32;
            // RE_FULLWIDTH_MAPPING: U+FF01..U+FF5E minus 0xFEE0.
            if (0xff01..=0xff5e).contains(&code) {
                char::from_u32(code - 0xfee0).unwrap_or(character)
            } else {
                character
            }
        })
        .collect();
    let composed = nfc(&mapped);
    // RE_IGNORED_MAPPING, then RE_FULL_STOP_MAPPING.
    composed
        .chars()
        .filter(|character| {
            let code = *character as u32;
            !matches!(
                code,
                0x00ad | 0x034f | 0x180b..=0x180d | 0x200b | 0xfe00..=0xfe0f | 0xe0100..=0xe01ef
            )
        })
        .map(|character| match character {
            '.' | '\u{3002}' | '\u{ff0e}' | '\u{ff61}' => '.',
            other => other,
        })
        .collect()
}

fn is_label(value: &str) -> bool {
    // `IsValidLabelLength` counts UTF-16 units in the original.
    let length = utf16_len(value);
    if length == 0 || length > 63 {
        return false;
    }
    is_puny_label(value) || is_unicode_label(value)
}

/// An `xn--` label: a punycode payload that decodes to a valid U-label.
fn is_puny_label(value: &str) -> bool {
    if !is_ace_prefixed(value) {
        return false;
    }
    let body = value[4..].to_ascii_lowercase();
    // A payload that starts with the delimiter, or is only a hyphen, has no basic characters before it.
    if body.find('-') == Some(0) {
        return false;
    }
    let Some(decoded) = punycode_decode(&body) else {
        return false;
    };
    // RFC 5890 2.3.2.1: a U-label must contain at least one non-ASCII character.
    if decoded.is_ascii() {
        return false;
    }
    is_unicode_label(&decoded)
}

fn is_ace_prefixed(value: &str) -> bool {
    // A label shorter than the prefix, or whose fourth byte falls inside a multi-byte character, is not
    // one; slicing at 4 would panic on the second case, so the check is on bytes.
    value
        .as_bytes()
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"xn--"))
}

fn is_unicode_label(value: &str) -> bool {
    let characters: Vec<char> = value.chars().collect();
    // RFC 5890 2.3.2.1: an A-label is at most 63 octets, so the punycode form must fit.
    if !value.is_ascii() && punycode_encode(value).len() + 4 > 63 {
        return false;
    }
    // RFC 5893: the Bidi rule applies whenever the label itself is right-to-left.
    if has_bidi_characters(value) && !satisfies_bidi_rule(value) {
        return false;
    }
    if has_invalid_hyphens(&characters) {
        return false;
    }
    // RFC 5891 4.2.3.2: must not begin with a combining mark.
    let Some(first) = characters.first() else {
        return false;
    };
    if crate::unicode::is_mark(*first as u32) {
        return false;
    }
    let mut has_japanese = false;
    for (index, character) in characters.iter().enumerate() {
        let code = *character as u32;
        if is_rfc5892_disallowed(code) {
            return false;
        }
        if !is_permitted_category(code) {
            return false;
        }
        if is_japanese_script(code) {
            has_japanese = true;
        }
        let previous = if index > 0 {
            Some(characters[index - 1] as u32)
        } else {
            None
        };
        let next = characters.get(index + 1).map(|c| *c as u32);
        match code {
            0x00b7 => {
                // MIDDLE DOT is only CONTEXTO between two `l`s.
                if previous != Some(0x6c) || next != Some(0x6c) {
                    return false;
                }
            }
            0x0375 => {
                // GREEK LOWER NUMERAL SIGN (KERAIA) follows a Greek letter.
                match next {
                    Some(next) if crate::unicode::in_ranges(crate::unicode::SCRIPT_GREEK, next) => {
                    }
                    _ => return false,
                }
            }
            0x05f3 | 0x05f4 => {
                // HEBREW GERESH and GERSHAYIM follow a Hebrew letter.
                match previous {
                    Some(previous)
                        if crate::unicode::in_ranges(crate::unicode::SCRIPT_HEBREW, previous) => {}
                    _ => return false,
                }
            }
            0x200c => {
                // ZWNJ: only after a virama (a full joining-type table is out of scope, as in the original).
                match previous {
                    Some(previous) if is_virama(previous) => {}
                    Some(previous) if previous >= 0x80 => {}
                    _ => return false,
                }
            }
            0x200d => {
                // ZWJ: only after a virama.
                match previous {
                    Some(previous) if is_virama(previous) => {}
                    _ => return false,
                }
            }
            _ => {}
        }
    }
    // RFC 5892 A.7: a KATAKANA MIDDLE DOT needs a Japanese character in the label.
    if value.contains('\u{30fb}') && !has_japanese {
        return false;
    }
    true
}

fn has_invalid_hyphens(characters: &[char]) -> bool {
    if characters.first() == Some(&'-') || characters.last() == Some(&'-') {
        return true;
    }
    // No hyphens in positions three and four, which the ACE prefix reserves.
    characters.len() >= 4 && characters[2] == '-' && characters[3] == '-'
}

/// The code points RFC 5892 marks DISALLOWED that TypeBox lists.
fn is_rfc5892_disallowed(code: u32) -> bool {
    matches!(
        code,
        0x0640 | 0x07fa | 0x302e | 0x302f | 0x3031 | 0x3032 | 0x3033 | 0x3034 | 0x3035 | 0x303b
    )
}

/// The viramas TypeBox lists.
fn is_virama(code: u32) -> bool {
    matches!(
        code,
        0x094d
            | 0x09cd
            | 0x0a4d
            | 0x0acd
            | 0x0b4d
            | 0x0bcd
            | 0x0c4d
            | 0x0ccd
            | 0x0d3b
            | 0x0d3c
            | 0x0d4d
            | 0x0dca
            | 0x1b44
            | 0x1baa
            | 0x1bab
            | 0xa9c0
            | 0x11046
            | 0x1107f
            | 0x110b9
            | 0x11133
            | 0x11134
            | 0x111c0
            | 0x11235
            | 0x1134d
            | 0x11442
            | 0x114c2
            | 0x115bf
            | 0x1163f
            | 0x116b6
            | 0x11c3f
            | 0x11d44
            | 0x11d45
    )
}

fn is_japanese_script(code: u32) -> bool {
    crate::unicode::in_ranges(crate::unicode::SCRIPT_HIRAGANA, code)
        || crate::unicode::in_ranges(crate::unicode::SCRIPT_KATAKANA, code)
        || crate::unicode::in_ranges(crate::unicode::SCRIPT_HAN, code)
}

/// TypeBox's composite `RE_PERMITTED_CATEGORY`: a letter, a separator, a decimal number, a combining
/// mark, or one of the CONTEXTO/PVALID exceptions.
fn is_permitted_category(code: u32) -> bool {
    crate::unicode::is_letter(code)
        || matches!(code, 0x002d | 0x002b | 0x002e | 0x002c | 0x003a | 0x002f)
        || crate::unicode::in_ranges(crate::unicode::DECIMAL_NUMBER, code)
        || crate::unicode::is_mark(code)
        || is_contexto_exception(code)
        || is_pvalid_exception(code)
}

fn is_contexto_exception(code: u32) -> bool {
    matches!(
        code,
        0x00b7 | 0x0375 | 0x05f3 | 0x05f4 | 0x200c | 0x200d | 0x30fb
    )
}

fn is_pvalid_exception(code: u32) -> bool {
    matches!(code, 0x00df | 0x03c2 | 0x06fd | 0x06fe | 0x0f0b | 0x3007)
}

// ---------------------------------------------------------------------------------------------------
// The Bidi rule (RFC 5893), on the classes TypeBox derives from scripts and categories
// ---------------------------------------------------------------------------------------------------

/// Whether the label contains a right-to-left character, which makes the whole domain a Bidi domain.
fn has_bidi_characters(value: &str) -> bool {
    if is_ace_prefixed(value) {
        let Some(decoded) = punycode_decode(&value[4..].to_ascii_lowercase()) else {
            return false;
        };
        return has_right_to_left_characters(&decoded);
    }
    has_right_to_left_characters(value)
}

fn has_right_to_left_characters(value: &str) -> bool {
    value.chars().any(|character| {
        matches!(
            bidi_class(character as u32),
            BidiClass::R | BidiClass::Al | BidiClass::An
        )
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BidiClass {
    R,
    Al,
    An,
    En,
    Nsm,
    L,
    On,
}

fn bidi_class(code: u32) -> BidiClass {
    if is_european_number(code) {
        BidiClass::En
    } else if crate::unicode::in_ranges(crate::unicode::SCRIPT_ARABIC, code)
        && crate::unicode::in_ranges(crate::unicode::DECIMAL_NUMBER, code)
    {
        BidiClass::An
    } else if crate::unicode::in_ranges(crate::unicode::NONSPACING_MARK, code) {
        BidiClass::Nsm
    } else if crate::unicode::in_ranges(crate::unicode::SCRIPT_HEBREW, code) {
        BidiClass::R
    } else if is_arabic_letter(code) {
        BidiClass::Al
    } else if crate::unicode::is_letter(code) {
        BidiClass::L
    } else {
        BidiClass::On
    }
}

// `RE_EUROPEAN_NUMBER`: ASCII digits and extended Arabic-Indic digits.
fn is_european_number(code: u32) -> bool {
    (0x30..=0x39).contains(&code) || (0x06f0..=0x06f9).contains(&code)
}

fn is_arabic_letter(code: u32) -> bool {
    crate::unicode::in_ranges(crate::unicode::SCRIPT_ARABIC, code)
        || crate::unicode::in_ranges(crate::unicode::SCRIPT_SYRIAC, code)
        || crate::unicode::in_ranges(crate::unicode::SCRIPT_THAANA, code)
        || crate::unicode::in_ranges(crate::unicode::SCRIPT_MANDAIC, code)
}

fn satisfies_bidi_rule(value: &str) -> bool {
    let mut is_rtl = false;
    let mut first = true;
    let mut saw_en = false;
    let mut saw_an = false;
    for character in value.chars() {
        let class = bidi_class(character as u32);
        if first {
            // Rule 1: the first character must be L, R or AL.
            match class {
                BidiClass::L | BidiClass::R | BidiClass::Al => {}
                _ => return false,
            }
            is_rtl = matches!(class, BidiClass::R | BidiClass::Al);
            first = false;
        }
        // Rules 2 and 5: only the direction's allowed classes may appear.
        let allowed = if is_rtl {
            matches!(
                class,
                BidiClass::R
                    | BidiClass::Al
                    | BidiClass::An
                    | BidiClass::En
                    | BidiClass::Nsm
                    | BidiClass::On
            )
        } else {
            matches!(
                class,
                BidiClass::L | BidiClass::En | BidiClass::Nsm | BidiClass::On
            )
        };
        if !allowed {
            return false;
        }
        match class {
            BidiClass::En => saw_en = true,
            BidiClass::An => saw_an = true,
            _ => {}
        }
    }
    // Rule 4: a right-to-left label may not mix European and Arabic numbers.
    !(is_rtl && saw_en && saw_an)
}

// ---------------------------------------------------------------------------------------------------
// Punycode (RFC 3492)
// ---------------------------------------------------------------------------------------------------

const PUNYCODE_BASE: u32 = 36;
const PUNYCODE_TMIN: u32 = 1;
const PUNYCODE_TMAX: u32 = 26;
const PUNYCODE_SKEW: u32 = 38;
const PUNYCODE_DAMP: u32 = 700;
const PUNYCODE_INITIAL_BIAS: u32 = 72;
const PUNYCODE_INITIAL_N: u32 = 128;

fn adapt(mut delta: u32, points: u32, first_time: bool) -> u32 {
    delta = if first_time {
        delta / PUNYCODE_DAMP
    } else {
        delta >> 1
    };
    delta += delta / points;
    let mut k = 0;
    while delta > ((PUNYCODE_BASE - PUNYCODE_TMIN) * PUNYCODE_TMAX) >> 1 {
        delta /= PUNYCODE_BASE - PUNYCODE_TMIN;
        k += PUNYCODE_BASE;
    }
    k + (PUNYCODE_BASE - PUNYCODE_TMIN + 1) * delta / (delta + PUNYCODE_SKEW)
}

/// The Unicode text a punycode payload decodes to, or `None` for a malformed one.
fn punycode_decode(payload: &str) -> Option<String> {
    let bytes = payload.as_bytes();
    let mut output: Vec<u32> = Vec::new();
    let delimiter = payload.rfind('-');
    if let Some(delimiter) = delimiter {
        for &byte in &bytes[..delimiter] {
            if byte >= 0x80 {
                return None;
            }
            output.push(u32::from(byte));
        }
    }
    let mut index = match delimiter {
        Some(delimiter) => delimiter + 1,
        None => 0,
    };
    let mut n = PUNYCODE_INITIAL_N;
    let mut i: u32 = 0;
    let mut bias = PUNYCODE_INITIAL_BIAS;
    while index < bytes.len() {
        let old_i = i;
        let mut weight: u32 = 1;
        let mut k = PUNYCODE_BASE;
        loop {
            let byte = *bytes.get(index)?;
            index += 1;
            let digit = match byte {
                b'a'..=b'z' => u32::from(byte - b'a'),
                b'0'..=b'9' => u32::from(byte - b'0') + 26,
                // Uppercase payload characters are not produced by `toLowerCase`, so they are invalid.
                _ => return None,
            };
            i = i.checked_add(digit.checked_mul(weight)?)?;
            let threshold = if k <= bias {
                PUNYCODE_TMIN
            } else if k >= bias + PUNYCODE_TMAX {
                PUNYCODE_TMAX
            } else {
                k - bias
            };
            if digit < threshold {
                break;
            }
            weight = weight.checked_mul(PUNYCODE_BASE - threshold)?;
            k += PUNYCODE_BASE;
        }
        let length = output.len() as u32 + 1;
        bias = adapt(i - old_i, length, old_i == 0);
        n = n.checked_add(i / length)?;
        i %= length;
        char::from_u32(n)?;
        output.insert(i as usize, n);
        i += 1;
    }
    output.iter().map(|&code| char::from_u32(code)).collect()
}

/// The punycode payload of a label (without the `xn--` prefix).
fn punycode_encode(input: &str) -> String {
    let basic: String = input.chars().filter(char::is_ascii).collect();
    let mut result = if basic.is_empty() {
        String::new()
    } else {
        format!("{basic}-")
    };
    let code_points: Vec<u32> = input.chars().map(|character| character as u32).collect();
    let mut n = PUNYCODE_INITIAL_N;
    let mut delta: u32 = 0;
    let mut bias = PUNYCODE_INITIAL_BIAS;
    let mut handled = basic.chars().count() as u32;
    while (handled as usize) < code_points.len() {
        let m = code_points
            .iter()
            .copied()
            .filter(|&code| code >= n)
            .min()
            .expect("an unhandled code point is at least n");
        delta += (m - n) * (handled + 1);
        n = m;
        for &code in &code_points {
            if code < n {
                delta += 1;
            } else if code == n {
                let mut q = delta;
                let mut k = PUNYCODE_BASE;
                loop {
                    let threshold = if k <= bias {
                        PUNYCODE_TMIN
                    } else if k >= bias + PUNYCODE_TMAX {
                        PUNYCODE_TMAX
                    } else {
                        k - bias
                    };
                    if q < threshold {
                        break;
                    }
                    let digit = threshold + (q - threshold) % (PUNYCODE_BASE - threshold);
                    result.push(digit_to_char(digit));
                    q = (q - threshold) / (PUNYCODE_BASE - threshold);
                    k += PUNYCODE_BASE;
                }
                result.push(digit_to_char(q));
                bias = adapt(delta, handled + 1, handled == basic.chars().count() as u32);
                delta = 0;
                handled += 1;
            }
        }
        delta += 1;
        n += 1;
    }
    result
}

fn digit_to_char(digit: u32) -> char {
    if digit < 26 {
        char::from(b'a' + digit as u8)
    } else {
        char::from(b'0' + (digit - 26) as u8)
    }
}

/// `hostname`: the ASCII label rules, which `hostname.rs` documents as the format's definition.
///
/// TypeBox's `IsHostname` is this function, and its `IsIdnHostname` is [`is_idn_hostname`]; the original
/// re-exports both from the same module. Keeping them together is why `hostname.rs` delegates here.
pub fn is_hostname(value: &str) -> bool {
    // TypeBox's `IsHostname` checks the total length and then each label, so a 256-character name fails.
    if value.is_empty() || utf16_len(value) > 253 {
        return false;
    }
    // A trailing dot is not part of an RFC 1123 host name, and TypeBox rejects it.
    if value.ends_with('.') {
        return false;
    }
    value.split('.').all(|label| {
        let length = utf16_len(label);
        length > 0 && length <= 63 && (is_puny_label(label) || is_ascii_label(label))
    })
}

/// An ASCII LDH label (RFC 5891 4.2.3.1): letters, digits and hyphens, no leading or trailing hyphen,
/// and no hyphens in positions three and four, which the ACE prefix reserves.
fn is_ascii_label(label: &str) -> bool {
    let characters: Vec<char> = label.chars().collect();
    if characters.first() == Some(&'-') || characters.last() == Some(&'-') {
        return false;
    }
    if characters.len() >= 4 && characters[2] == '-' && characters[3] == '-' {
        return false;
    }
    characters
        .iter()
        .all(|character| character.is_ascii_alphanumeric() || *character == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn punycode_round_trips() {
        // The original's Decode("nxasmq6b") is "βόλοσ" and Encode("실례") is "9n2bp8q"; both
        // were measured by running them, not copied from the punycode RFC examples.
        assert_eq!(punycode_decode("nxasmq6b").as_deref(), Some("βόλοσ"));
        assert_eq!(punycode_encode("실례"), "9n2bp8q");
        assert_eq!(
            punycode_decode("ihqwcrb4cv8a8dqg056pqjye").as_deref(),
            Some("他们为什么不说中文")
        );
    }

    #[test]
    fn hostnames_apply_label_rules() {
        assert!(is_idn_hostname("hostname"));
        assert!(is_idn_hostname("실례.테스트"));
        assert!(is_idn_hostname("café.com"));
        assert!(is_idn_hostname("xn--NXASMQ6B"));
        assert!(!is_idn_hostname("-hello"));
        assert!(!is_idn_hostname("hello-"));
        assert!(!is_idn_hostname("a..b"));
        assert!(!is_idn_hostname("example."));
        assert!(!is_idn_hostname(""));
        assert!(!is_idn_hostname("실〮례"));
        assert!(is_idn_hostname("a。b"));
    }

    #[test]
    fn contextual_rules_apply() {
        assert!(is_idn_hostname("l·l"));
        assert!(!is_idn_hostname("a·l"));
        assert!(!is_idn_hostname("·l"));
        assert!(is_idn_hostname("α͵β"));
        assert!(!is_idn_hostname("α͵S"));
        assert!(is_idn_hostname("א׳ב"));
        assert!(!is_idn_hostname("A׳ב"));
        assert!(is_idn_hostname("・ぁ"));
        assert!(!is_idn_hostname("def・abc"));
        assert!(!is_idn_hostname("ب٠۰"));
        assert!(is_idn_hostname("ب٠ب"));
        assert!(!is_idn_hostname("क‍ष"));
        assert!(is_idn_hostname("क्‍ष"));
    }

    #[test]
    fn idn_emails_check_both_halves() {
        assert!(is_idn_email("joe.bloggs@example.com"));
        assert!(is_idn_email("실례@실례.테스트"));
        assert!(is_idn_email("cafe\u{301}@example.com"));
        assert!(!is_idn_email("2962"));
        assert!(!is_idn_email("δοκιμή@-example.com"));
        assert!(!is_idn_email("δοκιμή@example..com"));
    }
}
