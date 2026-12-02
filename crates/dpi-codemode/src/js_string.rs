// JavaScript `String.prototype.trim` and `trimStart`, which the source format depends on.
//
// Not `str::trim`: ECMAScript's whitespace set is `WhiteSpace | LineTerminator`, which includes
// U+FEFF (a `Cf`, not `White_Space`, so Rust trims it only when it is outside the ASCII set it
// special-cases) and excludes U+0085 and U+200E/200F. The difference is observable: a script whose
// first line starts with a zero-width no-break space is *not* an options line to JavaScript.

/// The characters `String.prototype.trim` removes.
pub fn is_trimmable(character: char) -> bool {
    matches!(
        character,
        '\u{9}'
            | '\u{a}'
            | '\u{b}'
            | '\u{c}'
            | '\u{d}'
            | '\u{20}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `text.trim()`.
pub fn trim(text: &str) -> &str {
    text.trim_matches(is_trimmable)
}

/// `text.trimStart()`.
pub fn trim_start(text: &str) -> &str {
    text.trim_start_matches(is_trimmable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ecmascript_whitespace_set_is_used_not_rusts() {
        assert_eq!(trim("\u{feff} x \u{feff}"), "x");
        // U+0085 is `White_Space` but not ECMAScript whitespace.
        assert_eq!(trim("\u{85}x"), "\u{85}x");
    }

    #[test]
    fn only_the_start_is_trimmed_when_asked() {
        assert_eq!(trim_start("  x  "), "x  ");
    }
}
