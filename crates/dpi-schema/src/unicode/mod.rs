// Unicode tables generated from V8, and the set lookups built on them.

pub mod nfc;
#[allow(clippy::all)]
mod nfc_tables;
#[allow(clippy::all)]
mod tables;

pub use tables::*;

/// Whether `code_point` is in a generated range table.
pub fn in_ranges(table: &[(u32, u32)], code_point: u32) -> bool {
    // The tables are sorted and non-overlapping, so a binary search settles it.
    table
        .binary_search_by(|&(start, end)| {
            if code_point < start {
                std::cmp::Ordering::Greater
            } else if code_point > end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// A Unicode property by the name a pattern writes it, with general-category aliases resolved.
///
/// Returns the table for `\p{...}` and `\P{...}`. The original hands the property to V8, which accepts
/// the canonical name and the short alias, and rejects anything else: an unknown property is a
/// `SyntaxError`, so the pattern does not compile and a schema using it fails to compile or rejects the
/// value it is checked against. [`property`] answering `None` reproduces that rejection.
pub fn property(name: &str) -> Option<&'static [(u32, u32)]> {
    let name = name.trim();
    // A script or general-category prefix restricts the property to that name space.
    let (space, name) = match name.split_once('=') {
        Some((space, value)) => (Some(space.trim()), value.trim()),
        None => (None, name),
    };
    match space {
        None => lookup(name),
        Some(space) if space.eq_ignore_ascii_case("Script") || space.eq_ignore_ascii_case("sc") => {
            lookup_script(name)
        }
        Some(space)
            if space.eq_ignore_ascii_case("General_Category")
                || space.eq_ignore_ascii_case("gc") =>
        {
            lookup(name)
        }
        Some(_) => None,
    }
}

fn lookup(name: &str) -> Option<&'static [(u32, u32)]> {
    // General category values, by canonical name and the two-letter alias L, Lu, Nd and so on.
    match name {
        "L" | "Letter" => return Some(LETTER),
        "Ll" | "Lowercase_Letter" => return Some(LOWERCASE_LETTER),
        "Lu" | "Uppercase_Letter" => return Some(UPPERCASE_LETTER),
        "Lt" | "Titlecase_Letter" => return Some(TITLECASE_LETTER),
        "Lm" | "Modifier_Letter" => return Some(MODIFIER_LETTER),
        "Lo" | "Other_Letter" => return Some(OTHER_LETTER),
        "M" | "Mark" => return Some(MARK),
        "Mn" | "Nonspacing_Mark" => return Some(NONSPACING_MARK),
        "Mc" | "Spacing_Mark" => return Some(SPACING_MARK),
        "Me" | "Enclosing_Mark" => return Some(ENCLOSING_MARK),
        "N" | "Number" => return Some(NUMBER),
        "Nd" | "Decimal_Number" => return Some(DECIMAL_NUMBER),
        "Nl" | "Letter_Number" => return Some(LETTER_NUMBER),
        "No" | "Other_Number" => return Some(OTHER_NUMBER),
        "P" | "Punctuation" => return Some(PUNCTUATION),
        "S" | "Symbol" => return Some(SYMBOL),
        "Z" | "Separator" => return Some(SEPARATOR),
        "Zs" | "Space_Separator" => return Some(SPACE_SEPARATOR),
        "C" | "Other" => return Some(OTHER),
        "Cc" | "Control" => return Some(CONTROL),
        "Cf" | "Format" => return Some(FORMAT),
        "Cs" | "Surrogate" => return Some(SURROGATE),
        "Co" | "Private_Use" => return Some(PRIVATE_USE),
        "Cn" | "Unassigned" => return Some(UNASSIGNED),
        // The aliases V8 accepts that are not the two-letter category names. `digit` really is
        // `\p{Nd}`: it matches the Bengali and Arabic-Indic digits, which the suite checks.
        "digit" => return Some(DECIMAL_NUMBER),
        "Lower" => return Some(LOWERCASE_LETTER),
        "Upper" => return Some(UPPERCASE_LETTER),
        _ => {}
    }
    // Binary properties, by their canonical name. `space` is `White_Space`'s alias in V8.
    match name {
        "ASCII" => Some(ASCII),
        "Any" => Some(ANY),
        "Assigned" => Some(ASSIGNED),
        "Alphabetic" | "Alpha" => Some(ALPHABETIC),
        "White_Space" | "space" => Some(WHITE_SPACE),
        "Hex_Digit" | "Hex" => Some(HEX_DIGIT),
        "ASCII_Hex_Digit" | "AHex" => Some(ASCII_HEX_DIGIT),
        "ID_Start" | "IDS" => Some(ID_START),
        "ID_Continue" | "IDC" => Some(ID_CONTINUE),
        "XID_Start" | "XIDS" => Some(XID_START),
        "XID_Continue" | "XIDC" => Some(XID_CONTINUE),
        "Emoji" => Some(EMOJI),
        "Emoji_Presentation" | "EPres" => Some(EMOJI_PRESENTATION),
        "Emoji_Modifier" | "EMod" => Some(EMOJI_MODIFIER),
        "Extended_Pictographic" | "ExtPict" => Some(EXTENDED_PICTOGRAPHIC),
        "Default_Ignorable_Code_Point" | "DI" => Some(DEFAULT_IGNORABLE_CODE_POINT),
        "Grapheme_Extend" | "Gr_Ext" => Some(GRAPHEME_EXTEND),
        "Grapheme_Base" | "Gr_Base" => Some(GRAPHEME_BASE),
        "Join_Control" => Some(JOIN_CONTROL),
        "Noncharacter_Code_Point" | "NChar" => Some(NONCHARACTER_CODE_POINT),
        "Variation_Selector" | "VS" => Some(VARIATION_SELECTOR),
        "Regional_Indicator" | "RI" => Some(REGIONAL_INDICATOR),
        "Math" => Some(MATH),
        "Dash" => Some(DASH),
        "Diacritic" | "Dia" => Some(DIACRITIC),
        "Pattern_Syntax" | "Pat_Syn" => Some(PATTERN_SYNTAX),
        "Pattern_White_Space" | "Pat_WS" => Some(PATTERN_WHITE_SPACE),
        "Quotation_Mark" | "QMark" => Some(QUOTATION_MARK),
        "Terminal_Punctuation" | "Term" => Some(TERMINAL_PUNCTUATION),
        "Unified_Ideograph" | "UIdeo" => Some(UNIFIED_IDEOGRAPH),
        "Ideographic" | "Ideo" => Some(IDEOGRAPHIC),
        "Radical" => Some(RADICAL),
        "Soft_Dotted" | "SD" => Some(SOFT_DOTTED),
        "Sentence_Terminal" | "STerm" => Some(SENTENCE_TERMINAL),
        "Logical_Order_Exception" | "LOE" => Some(LOGICAL_ORDER_EXCEPTION),
        "Extender" | "Ext" => Some(EXTENDER),
        "Deprecated" | "Dep" => Some(DEPRECATED),
        "Changes_When_Lowercased" | "CWL" => Some(CHANGES_WHEN_LOWERCASED),
        "Changes_When_Uppercased" | "CWU" => Some(CHANGES_WHEN_UPPERCASED),
        "Changes_When_Titlecased" | "CWT" => Some(CHANGES_WHEN_TITLECASED),
        "Changes_When_Casefolded" | "CWCF" => Some(CHANGES_WHEN_CASEFOLDED),
        "Changes_When_Casemapped" | "CWCM" => Some(CHANGES_WHEN_CASEMAPPED),
        "Cased" => Some(CASED),
        "Case_Ignorable" | "CI" => Some(CASE_IGNORABLE),
        _ => None,
    }
}

fn lookup_script(name: &str) -> Option<&'static [(u32, u32)]> {
    match name {
        "Greek" | "Grek" => Some(SCRIPT_GREEK),
        "Hebrew" | "Hebr" => Some(SCRIPT_HEBREW),
        "Hiragana" | "Hira" => Some(SCRIPT_HIRAGANA),
        "Katakana" | "Kana" => Some(SCRIPT_KATAKANA),
        "Han" | "Hani" => Some(SCRIPT_HAN),
        "Arabic" | "Arab" => Some(SCRIPT_ARABIC),
        "Syriac" | "Syrc" => Some(SCRIPT_SYRIAC),
        "Thaana" | "Thaa" => Some(SCRIPT_THAANA),
        "Mandaic" | "Mand" => Some(SCRIPT_MANDAIC),
        _ => None,
    }
}

/// The general category of a code point, as one of the tables above.
///
/// `\p{L}` and `\p{Nd}` are two of them, but the formats' IDNA rules need the *category* of a
/// character (is it a letter, a mark, a number?) as a single answer, so this returns the most specific
/// category the generated tables can name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    /// An uppercase letter.
    Uppercase,
    /// A lowercase letter.
    Lowercase,
    /// A titlecase letter.
    Titlecase,
    /// A modifier letter.
    Modifier,
    /// Any other letter.
    OtherLetter,
    /// A nonspacing mark.
    NonspacingMark,
    /// A spacing combining mark.
    SpacingMark,
    /// An enclosing mark.
    EnclosingMark,
    /// A decimal digit.
    DecimalNumber,
    /// A letter number.
    LetterNumber,
    /// Any other number.
    OtherNumber,
    /// A space separator.
    SpaceSeparator,
    /// A control character.
    Control,
    /// A format character.
    Format,
    /// A private-use character.
    PrivateUse,
    /// A surrogate code point (unreachable from a Rust string).
    Surrogate,
    /// An unassigned code point.
    Unassigned,
    /// Another punctuation, symbol or separator.
    Other,
}

/// The category of a code point.
pub fn category(code_point: u32) -> Category {
    if in_ranges(UPPERCASE_LETTER, code_point) {
        Category::Uppercase
    } else if in_ranges(LOWERCASE_LETTER, code_point) {
        Category::Lowercase
    } else if in_ranges(TITLECASE_LETTER, code_point) {
        Category::Titlecase
    } else if in_ranges(MODIFIER_LETTER, code_point) {
        Category::Modifier
    } else if in_ranges(OTHER_LETTER, code_point) {
        Category::OtherLetter
    } else if in_ranges(NONSPACING_MARK, code_point) {
        Category::NonspacingMark
    } else if in_ranges(SPACING_MARK, code_point) {
        Category::SpacingMark
    } else if in_ranges(ENCLOSING_MARK, code_point) {
        Category::EnclosingMark
    } else if in_ranges(DECIMAL_NUMBER, code_point) {
        Category::DecimalNumber
    } else if in_ranges(LETTER_NUMBER, code_point) {
        Category::LetterNumber
    } else if in_ranges(OTHER_NUMBER, code_point) {
        Category::OtherNumber
    } else if in_ranges(SPACE_SEPARATOR, code_point) {
        Category::SpaceSeparator
    } else if in_ranges(CONTROL, code_point) {
        Category::Control
    } else if in_ranges(FORMAT, code_point) {
        Category::Format
    } else if in_ranges(PRIVATE_USE, code_point) {
        Category::PrivateUse
    } else if in_ranges(SURROGATE, code_point) {
        Category::Surrogate
    } else if in_ranges(UNASSIGNED, code_point) {
        Category::Unassigned
    } else {
        Category::Other
    }
}

/// Whether the code point is a letter (`\p{L}`).
pub fn is_letter(code_point: u32) -> bool {
    in_ranges(LETTER, code_point)
}

/// Whether the code point is a combining mark (`\p{M}`).
pub fn is_mark(code_point: u32) -> bool {
    in_ranges(MARK, code_point)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_and_digits_classify() {
        assert!(is_letter('é' as u32));
        assert!(in_ranges(DECIMAL_NUMBER, '৪' as u32));
        assert!(!in_ranges(DECIMAL_NUMBER, 'x' as u32));
        assert_eq!(category('a' as u32), Category::Lowercase);
        assert_eq!(category(' ' as u32), Category::SpaceSeparator);
    }

    #[test]
    fn property_names_resolve_like_a_pattern_writes_them() {
        assert!(property("Letter").is_some());
        assert!(property("L").is_some());
        assert_eq!(property("digit"), Some(DECIMAL_NUMBER));
        assert!(property("Digit").is_none());
        assert!(property("Alnum").is_none());
        assert!(property("Script=Greek").is_some());
        assert!(property("sc=Grek").is_some());
        assert!(property("gc=Lu").is_some());
        assert!(property("Latin").is_none());
        assert!(property("Alnum").is_none());
    }
}
