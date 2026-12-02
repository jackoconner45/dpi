// How a key is spelled in a hint, and the hint itself.
//
// Ported from `keybinding-hints.ts`. The formatting is pure; the key list comes from the shared
// keybindings manager, which is why this is a function rather than a constant.

use dpi_tui::keybindings::get_keybindings;
use dpi_tui::keys::KeyId;

use crate::modes::interactive::theme::theme::{Theme, current_theme};

/// How a key is spelled in a hint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyTextFormatOptions {
    /// Capitalize each part, as a dialog's button does.
    pub capitalize: bool,
}

/// Turns a key identifier into the text a user reads.
///
/// `/` separates alternatives and `+` joins modifiers, so both are preserved while each part is
/// formatted. On macOS `alt` reads as `option`, which is the key's name on that keyboard - the original
/// branches on `process.platform === "darwin"`.
#[must_use]
pub fn format_key_text(key: &str, options: KeyTextFormatOptions) -> String {
    key.split('/')
        .map(|alternative| {
            alternative
                .split('+')
                .map(|part| format_key_part(part, options))
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Formats one part of a key, applying the platform name and the capitalization.
fn format_key_part(part: &str, options: KeyTextFormatOptions) -> String {
    let display = if cfg!(target_os = "macos") && part.eq_ignore_ascii_case("alt") {
        "option"
    } else {
        part
    };
    if options.capitalize {
        let mut chars = display.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => String::new(),
        }
    } else {
        display.to_owned()
    }
}

/// The keys bound to `keybinding`, as a hint reads them.
#[must_use]
pub fn key_text(keybinding: &str) -> String {
    format_keys(
        &get_keybindings().get_keys(keybinding),
        KeyTextFormatOptions::default(),
    )
}

/// The same, capitalized, as a dialog button shows it.
#[must_use]
pub fn key_display_text(keybinding: &str) -> String {
    format_keys(
        &get_keybindings().get_keys(keybinding),
        KeyTextFormatOptions { capitalize: true },
    )
}

/// `key_text` for a list of keys, joined by `/`.
fn format_keys(keys: &[KeyId], options: KeyTextFormatOptions) -> String {
    if keys.is_empty() {
        return String::new();
    }
    let joined = keys.iter().map(KeyId::as_str).collect::<Vec<_>>().join("/");
    format_key_text(&joined, options)
}

/// A hint: the key in `dim`, the description in `muted`.
#[must_use]
pub fn key_hint(theme: &'static Theme, keybinding: &str, description: &str) -> String {
    key_hint_with(theme, keybinding, description)
}

/// A hint using any `&Theme` reference.
#[must_use]
pub fn key_hint_with(theme: &Theme, keybinding: &str, description: &str) -> String {
    format!(
        "{}{}",
        theme.fg("dim", &key_text(keybinding)),
        theme.fg("muted", &format!(" {description}"))
    )
}

/// A hint using the currently active theme.
#[must_use]
pub fn key_hint_active(keybinding: &str, description: &str) -> String {
    let t = current_theme();
    key_hint_with(&t, keybinding, description)
}

/// A hint for a key that is not a binding, such as a literal `Esc`.
#[must_use]
pub fn raw_key_hint(theme: &'static Theme, key: &str, description: &str) -> String {
    raw_key_hint_with(theme, key, description)
}

/// A literal key hint using any `&Theme` reference.
#[must_use]
pub fn raw_key_hint_with(theme: &Theme, key: &str, description: &str) -> String {
    format!(
        "{}{}",
        theme.fg(
            "dim",
            &format_key_text(key, KeyTextFormatOptions::default())
        ),
        theme.fg("muted", &format!(" {description}"))
    )
}

/// A literal key hint using the currently active theme.
#[must_use]
pub fn raw_key_hint_active(key: &str, description: &str) -> String {
    let t = current_theme();
    raw_key_hint_with(&t, key, description)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternatives_and_modifiers_are_preserved() {
        assert_eq!(
            format_key_text("ctrl+c/esc", KeyTextFormatOptions::default()),
            "ctrl+c/esc"
        );
        assert_eq!(
            format_key_text("shift+alt+x", KeyTextFormatOptions::default()),
            "shift+alt+x"
        );
    }

    #[test]
    fn capitalizing_capitalizes_each_part_not_the_whole_string() {
        assert_eq!(
            format_key_text("ctrl+c", KeyTextFormatOptions { capitalize: true }),
            "Ctrl+C"
        );
    }

    #[test]
    fn a_hint_colours_the_key_and_the_description_differently() {
        use crate::modes::interactive::theme::theme::default_theme;
        let hint = key_hint(default_theme(), "submit", "send");
        // Both tokens resolve, so the hint carries two sequences.
        assert!(hint.contains('\x1b'), "got {hint:?}");
        assert!(hint.contains("send"));
    }
}
