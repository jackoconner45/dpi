// Character classification: the JS regex classes marked's scanners test, and the CJK ranges.
//
// Every predicate here is backed by a table generated from the engine the original runs on
// (`char_tables.rs`), so the port classifies text exactly as the original does rather than
// following whatever Unicode version a Rust crate happens to ship.

use crate::char_tables::{ALPHANUMERIC, PUNCTUATION, SPACE, SYMBOL, URL_PUNCTUATION};

/// Whether `ch` is in one of the generated ranges, by binary search.
fn in_table(table: &[(u32, u32)], ch: char) -> bool {
    let code = ch as u32;
    table
        .binary_search_by(|&(lo, hi)| {
            if code < lo {
                std::cmp::Ordering::Greater
            } else if code > hi {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// JS `/\s/`: whitespace, including the Unicode space separators and `\u{feff}`.
pub(crate) fn is_space(ch: char) -> bool {
    in_table(SPACE, ch)
}

/// JS `/\p{P}/`: the punctuation general category.
pub(crate) fn is_punctuation(ch: char) -> bool {
    in_table(PUNCTUATION, ch)
}

/// JS `/\p{S}/`: the symbol general category.
pub(crate) fn is_symbol(ch: char) -> bool {
    in_table(SYMBOL, ch)
}

/// JS `/[\p{P}\p{S}]/u`: the "punct" class every flanking rule is written against.
pub(crate) fn is_punct_or_symbol(ch: char) -> bool {
    is_punctuation(ch) || is_symbol(ch)
}

/// JS `/[\p{L}\p{N}]/u`: letters and numbers, the `_` intraword test.
pub(crate) fn is_alphanumeric(ch: char) -> bool {
    in_table(ALPHANUMERIC, ch)
}

/// The exact CJK range list from `marked-cjk-friendly/dist/index.js` line 2.
///
/// Copied verbatim as ranges rather than approximated: the plugin's whole behaviour depends on
/// which characters count as CJK for delimiter flanking, and the list is far wider than the Han
/// block (it includes Hangul, kana, CJK punctuation, the compat ideographs, and the SMP ideograph
/// planes). Ranges are inclusive.
const CJK_RANGES: &[(u32, u32)] = &[
    (0x1100, 0x11ff),
    (0x20a9, 0x20a9),
    (0x2329, 0x232a),
    (0x2630, 0x2637),
    (0x268a, 0x268f),
    (0x2e80, 0x2e99),
    (0x2e9b, 0x2ef3),
    (0x2f00, 0x2fd5),
    (0x2ff0, 0x303e),
    (0x3041, 0x3096),
    (0x3099, 0x30ff),
    (0x3105, 0x312f),
    (0x3131, 0x318e),
    (0x3190, 0x31e5),
    (0x31ef, 0x321e),
    (0x3220, 0x3247),
    (0x3250, 0xa48c),
    (0xa490, 0xa4c6),
    (0xa960, 0xa97c),
    (0xac00, 0xd7a3),
    (0xd7b0, 0xd7c6),
    (0xd7cb, 0xd7fb),
    (0xf900, 0xfaff),
    (0xfe10, 0xfe19),
    (0xfe30, 0xfe52),
    (0xfe54, 0xfe66),
    (0xfe68, 0xfe6b),
    (0xff01, 0xffbe),
    (0xffc2, 0xffc7),
    (0xffca, 0xffcf),
    (0xffd2, 0xffd7),
    (0xffda, 0xffdc),
    (0xffe0, 0xffe6),
    (0xffe8, 0xffee),
    (0x16fe0, 0x16fe4),
    (0x16ff0, 0x16ff6),
    (0x17000, 0x18cda),
    (0x18cff, 0x18d20),
    (0x18d80, 0x18df2),
    (0x18e00, 0x19191),
    (0x191a0, 0x191d2),
    (0x1aff0, 0x1aff3),
    (0x1aff5, 0x1affb),
    (0x1affd, 0x1affe),
    (0x1b000, 0x1b128),
    (0x1b132, 0x1b132),
    (0x1b150, 0x1b152),
    (0x1b155, 0x1b155),
    (0x1b164, 0x1b168),
    (0x1b170, 0x1b2fb),
    (0x1d300, 0x1d356),
    (0x1d360, 0x1d376),
    (0x1f1ae, 0x1f1ae),
    (0x1f200, 0x1f200),
    (0x1f202, 0x1f202),
    (0x1f210, 0x1f219),
    (0x1f21b, 0x1f22e),
    (0x1f230, 0x1f231),
    (0x1f237, 0x1f237),
    (0x1f23b, 0x1f23b),
    (0x1f240, 0x1f248),
    (0x1f260, 0x1f265),
    (0x1f7da, 0x1f7da),
    (0x20000, 0x3fffd),
];

/// Whether `ch` is in the plugin's CJK range list.
pub(crate) fn is_cjk(ch: char) -> bool {
    in_table(CJK_RANGES, ch)
}

/// The TUI's `cjkPunctuationRegex` from `packages/tui/src/utils.ts`: a character at which a bare
/// URL stops.
///
/// The original regex is `(?:(?=\p{Punctuation})[\p{Script_Extensions=Han}...]|[，．：；！？（）［］｛｝“”‘’…—])`:
/// punctuation that is also CJK script, or one of the listed fullwidth marks. Both branches reduce
/// to a per-character test, so this is the generated table rather than a re-derivation of the
/// script-extension sets.
pub(crate) fn ends_bare_url(ch: char) -> bool {
    in_table(URL_PUNCTUATION, ch)
}
