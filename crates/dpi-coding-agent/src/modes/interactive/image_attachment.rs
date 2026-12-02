// Attaching images from the clipboard, dropped files and `@file` arguments.
//
// Ported from `handleClipboardPaste` and `handleRightClickPaste` in `interactive-mode.ts`, and the
// `quoteIfNeeded` helper the bash mode shares. The backend readers are already ported
// (`utils/clipboard.rs`, `utils/clipboard_image.rs`); what lives here is the decision about what a
// paste becomes and the exact text it inserts, which is the half a driver must not guess at.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::utils::clipboard_image::ClipboardImage;

/// What a clipboard paste resolves to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Paste {
    /// File paths from the clipboard, already joined for the editor's current mode.
    Files(String),
    /// An image written to a temporary file; the editor inserts this path.
    Image(PathBuf),
    /// Plain clipboard text.
    Text(String),
    /// The clipboard had something, but it cannot be pasted.
    Refused(String),
}

/// `quoteIfNeeded`: a shell-safe word for bash mode.
///
/// A value made only of the characters a shell leaves alone is returned unchanged; anything else is
/// single-quoted with the original's `'\''` escape. That leaves the common path (a path with dots,
/// slashes and dashes) readable in the editor, which is what the feature is for.
#[must_use]
pub fn quote_if_needed(value: &str) -> String {
    let safe = !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '_' | '-' | '.' | '/' | '~' | ':' | '@')
        });
    if safe {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Whether a clipboard file path is unsafe to insert.
///
/// The original refuses a path containing a control character: such a path cannot be shown without
/// the terminal acting on it, and a paste is not the place to discover that.
#[must_use]
pub fn has_control_character(value: &str) -> bool {
    value.chars().any(|character| character.is_control())
}

/// The text to insert for a set of clipboard file paths, as the editor's mode decides.
///
/// Bash mode joins with a space and quotes each path, because the text becomes a command line. A
/// prompt joins with newlines, because each path is a line the model reads.
pub fn file_paths_text(file_paths: &[String], bash_mode: bool) -> Result<String, String> {
    if file_paths.iter().any(|path| has_control_character(path)) {
        return Err("Clipboard file path contains control characters".to_owned());
    }
    Ok(if bash_mode {
        file_paths
            .iter()
            .map(|path| quote_if_needed(path))
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        file_paths.join("\n")
    })
}

/// Adds the separating spaces a paste needs at the cursor.
///
/// The original inspects the character before and after the cursor so a pasted path does not fuse
/// with a word it is inserted next to. A missing neighbour (start or end of the buffer) adds no
/// space.
#[must_use]
pub fn with_cursor_spacing(text: &str, before: Option<char>, after: Option<char>) -> String {
    let leading = before.is_some_and(|character| !character.is_whitespace());
    let trailing = after.is_some_and(|character| !character.is_whitespace());
    let mut out = String::new();
    if leading {
        out.push(' ');
    }
    out.push_str(text);
    if trailing {
        out.push(' ');
    }
    out
}

/// Decides what a clipboard paste inserts.
///
/// The order is the original's and it is the point: copied files win over an image, which wins over
/// text. A file path with a control character refuses the whole paste rather than silently falling
/// through to text, because that would paste a different thing than the user copied.
#[must_use]
pub fn resolve_paste(
    file_paths: Option<Vec<String>>,
    image: Option<&ClipboardImage>,
    text: Option<String>,
    bash_mode: bool,
    scratch_dir: &Path,
) -> Paste {
    if let Some(file_paths) = file_paths.filter(|paths| !paths.is_empty()) {
        return match file_paths_text(&file_paths, bash_mode) {
            Ok(text) => Paste::Files(text),
            Err(message) => Paste::Refused(message),
        };
    }
    if let Some(image) = image {
        return match write_clipboard_image(image, scratch_dir) {
            Ok(path) => Paste::Image(path),
            Err(error) => Paste::Refused(format!("Failed to paste from clipboard: {error}")),
        };
    }
    match text {
        Some(text) if !text.is_empty() => Paste::Text(text),
        _ => Paste::Refused("The clipboard is empty".to_owned()),
    }
}

/// Writes a clipboard image to a temporary file and answers its path.
///
/// The original names the file `dpi-clipboard-<uuid>.<ext>` in `os.tmpdir()`. The crate owns no
/// randomness (docs/PLAN.md), so the unique part is the process id and a counter - the same rule
/// `utils/tools_manager.rs` uses for its extraction directory. A caller that wants its own
/// directory passes it in; the editor uses the process temporary directory.
pub fn write_clipboard_image(image: &ClipboardImage, directory: &Path) -> std::io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let extension = crate::utils::clipboard_image::extension_for_image_mime_type(&image.mime_type)
        .unwrap_or("png");
    let name = format!(
        "dpi-clipboard-{}-{}.{extension}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let path = directory.join(name);
    std::fs::write(&path, &image.bytes)?;
    Ok(path)
}

/// The bracketed-paste wrapper a right-click paste feeds the focused component.
///
/// `readClipboardText` plus `\x1b[200~...\x1b[201~`: the terminal marks the text as one paste so the
/// editor does not interpret a newline inside it as a submit.
#[must_use]
pub fn bracketed_paste(text: &str) -> String {
    format!("\x1b[200~{text}\x1b[201~")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(mime: &str, bytes: &[u8]) -> ClipboardImage {
        ClipboardImage {
            bytes: bytes.to_vec(),
            mime_type: mime.to_owned(),
        }
    }

    #[test]
    fn quoting_leaves_safe_words_alone_and_escapes_the_rest() {
        assert_eq!(quote_if_needed("/work/a-b_c.rs"), "/work/a-b_c.rs");
        assert_eq!(quote_if_needed("~/x"), "~/x");
        assert_eq!(quote_if_needed("with space"), "'with space'");
        assert_eq!(quote_if_needed("it's"), "'it'\\''s'");
        assert_eq!(quote_if_needed(""), "''");
    }

    #[test]
    fn a_prompt_paste_joins_with_newlines_and_a_bash_paste_with_spaces() {
        let paths = vec!["/a b".to_owned(), "/c".to_owned()];
        assert_eq!(file_paths_text(&paths, false).expect("text"), "/a b\n/c");
        assert_eq!(file_paths_text(&paths, true).expect("text"), "'/a b' /c");
    }

    #[test]
    fn a_control_character_refuses_the_whole_paste() {
        let paths = vec!["/ok".to_owned(), "/bad\u{7}".to_owned()];
        assert_eq!(
            file_paths_text(&paths, false),
            Err("Clipboard file path contains control characters".to_owned())
        );
    }

    #[test]
    fn pasted_text_is_padded_against_non_whitespace_neighbours_only() {
        assert_eq!(with_cursor_spacing("x", None, None), "x");
        assert_eq!(with_cursor_spacing("x", Some('a'), Some('b')), " x ");
        assert_eq!(with_cursor_spacing("x", Some(' '), Some('b')), "x ");
        assert_eq!(with_cursor_spacing("x", Some('a'), Some('\n')), " x");
    }

    #[test]
    fn files_win_over_an_image_which_wins_over_text() {
        let dir = std::env::temp_dir();
        let image = image("image/png", b"png");
        let paste = resolve_paste(
            Some(vec!["/a".to_owned()]),
            Some(&image),
            Some("text".to_owned()),
            false,
            &dir,
        );
        assert_eq!(paste, Paste::Files("/a".to_owned()));

        let paste = resolve_paste(None, Some(&image), Some("text".to_owned()), false, &dir);
        match paste {
            Paste::Image(path) => {
                assert_eq!(std::fs::read(&path).expect("written"), b"png");
                let _ = std::fs::remove_file(path);
            }
            other => panic!("expected an image paste, got {other:?}"),
        }

        let paste = resolve_paste(None, None, Some("text".to_owned()), false, &dir);
        assert_eq!(paste, Paste::Text("text".to_owned()));
    }

    #[test]
    fn an_empty_clipboard_is_reported_rather_than_inserting_nothing() {
        let paste = resolve_paste(
            None,
            None,
            Some(String::new()),
            false,
            &std::env::temp_dir(),
        );
        assert_eq!(paste, Paste::Refused("The clipboard is empty".to_owned()));
    }

    #[test]
    fn a_clipboard_image_is_named_for_its_mime_type() {
        let dir = std::env::temp_dir();
        let image = image("image/jpeg", b"jpg");
        let path = write_clipboard_image(&image, &dir).expect("written");
        assert!(path.to_string_lossy().ends_with(".jpg"), "{path:?}");
        assert!(path.to_string_lossy().contains("dpi-clipboard-"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_right_click_paste_is_bracketed() {
        assert_eq!(bracketed_paste("hi"), "\u{1b}[200~hi\u{1b}[201~");
    }
}
