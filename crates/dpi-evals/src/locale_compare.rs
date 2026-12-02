// `localeCompare` ordering for the strings this crate sorts, ported from `dpi-tui`'s `locale_compare`.
//
// `packages/evals` sorts eval-set names, case ids, model identities and discovered file names with
// JavaScript `localeCompare`, which is ICU root collation, not code-point order. This reproduces it
// for printable ASCII (primary weights case-folded, then lowercase first); other characters fall
// back to code point order after all ASCII. See `dpi-tui/src/autocomplete.rs` for the provenance of
// the ordering table; kept as a copy because dpi-evals must not depend on the TUI crate.

use std::cmp::Ordering;

/// Printable ASCII in ICU root collation order with case folded: the primary weights
/// `localeCompare` gives these characters (recorded from Node `localeCompare`, as in `dpi-tui`).
const ASCII_PRIMARY_ORDER: &str =
    " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789abcdefghijklmnopqrstuvwxyz";

/// The primary collation weight of a character: its position in [`ASCII_PRIMARY_ORDER`] after case
/// folding. Characters outside printable ASCII sort after all of it, by code point.
fn primary_weight(ch: char) -> u32 {
    if ch.is_ascii_graphic() || ch == ' ' {
        let folded = ch.to_ascii_lowercase();
        if let Some(position) = ASCII_PRIMARY_ORDER.find(folded) {
            return position as u32;
        }
    }
    1000 + u32::from(ch)
}

/// Compare two strings the way JavaScript's `localeCompare` does, for the strings sorted here.
#[must_use]
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    let mut left_chars = left.chars();
    let mut right_chars = right.chars();
    loop {
        match (left_chars.next(), right_chars.next()) {
            (None, None) => break,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(left_char), Some(right_char)) => {
                let ordering = primary_weight(left_char).cmp(&primary_weight(right_char));
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
        }
    }
    // Primary weights are equal, so the strings differ only in case: lowercase sorts first.
    for (left_char, right_char) in left.chars().zip(right.chars()) {
        if left_char.is_uppercase() != right_char.is_uppercase() {
            return if left_char.is_uppercase() {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
    }
    Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_sorts_case_folded_with_lowercase_first() {
        assert_eq!(locale_compare("a.txt", "B.txt"), Ordering::Less);
        assert_eq!(locale_compare("README.md", "readme.md"), Ordering::Greater);
        assert_eq!(locale_compare("_x", "-y"), Ordering::Less);
        assert_eq!(locale_compare("same", "same"), Ordering::Equal);
    }
}
