// Byte order marks and the whitespace set JavaScript's text functions use.
//
// `utils/text.ts`. A UTF-8 file that starts with `EF BB BF` decodes to a leading U+FEFF, which is not
// part of the document; callers that compare or re-encode the text need it separate.
//
// The whitespace predicate is here because two ported modules need the same set: `utils/json.ts`
// skips `\s` between a trailing comma and its brace, and `core/tools/truncate.ts` asks whether a line
// is blank with `String.prototype.trim`, which uses the same set. It is not `char::is_whitespace`:
// JavaScript's set includes U+FEFF and keeps U+0085, so the two differ at both ends.

/// A decoded text split into its byte order mark and the text after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitBom<'a> {
    /// The mark, or an empty string when the text had none.
    pub bom: &'a str,
    /// The text without the mark.
    pub text: &'a str,
}

/// Splits a leading UTF-8 byte order mark from decoded text.
#[must_use]
pub fn split_bom(content: &str) -> SplitBom<'_> {
    match content.strip_prefix('\u{FEFF}') {
        Some(text) => SplitBom {
            bom: "\u{FEFF}",
            text,
        },
        None => SplitBom {
            bom: "",
            text: content,
        },
    }
}

/// Removes a leading UTF-8 byte order mark from decoded text.
#[must_use]
pub fn strip_bom(content: &str) -> &str {
    split_bom(content).text
}

/// Whether a character is in JavaScript's `\s` set, which `String.prototype.trim` also uses.
pub(crate) fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}
