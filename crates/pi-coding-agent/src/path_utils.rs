// Where the file tools look, and the macOS spellings of a path a user typed.
//
// `core/tools/path-utils.ts`. Two jobs: turn what the model wrote into a path the host can open
// (`~`, `@`, a `file:` URL, a non-breaking space copied out of a file manager), and find a macOS
// screenshot whose name the shell mangled, so "read the 10.30 screenshot" works.
//
// ## What this module carries that the original imports
//
// `expandPath` and `resolveToCwd` are thin wrappers over `utils/paths.ts`, which is a separate
// pending module. Only the two operations they name are implemented here: unicode-space
// normalization, `@` stripping, `~` expansion, `file:` URLs and `node:path.resolve`'s lexical fold.
// The rest of that module (`isLocalPath`, revisions, cloud-sync attributes) is not this file's
// business.
//
// ## Two macOS variants are not attempted
//
//   * **NFD normalization.** macOS stores filenames decomposed; producing the variant needs Unicode
//     data tables that this crate has no dependency for. The other variants (narrow no-break space
//     before `AM`/`PM`, curly apostrophes) are plain character replacements and are kept.
//   * **The async resolver.** The original has a sync and an async entry point that differ only in
//     which `access` call checks existence. One resolver serves both here; the check is a metadata
//     syscall either way, so a caller on an async runtime should run it on a blocking task when the
//     filesystem is slow.

use std::path::{Component, Path, PathBuf};

/// The space macOS puts before `AM`/`PM` in a screenshot's name.
const NARROW_NO_BREAK_SPACE: char = '\u{202F}';

/// The apostrophe macOS uses in names such as `Capture d’écran`.
const RIGHT_SINGLE_QUOTE: char = '\u{2019}';

/// The Unicode spaces a path can acquire by being copied from a document or a file manager.
fn normalize_unicode_spaces(text: &str) -> String {
    text.chars()
        .map(|character| match character {
            '\u{A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

/// Whether `file_path` exists, as `accessSync(path, F_OK)` answers.
#[must_use]
pub fn path_exists(file_path: &str) -> bool {
    Path::new(file_path).exists()
}

/// Expands what a user typed into a path: unicode spaces, a leading `@`, `~`, and a `file:` URL.
///
/// A malformed `file:` URL is returned as typed; the original's `fileURLToPath` throws there.
#[must_use]
pub fn expand_path(file_path: &str) -> String {
    normalize_input(file_path)
}

/// Resolves a path relative to `cwd`, expanding `~`, `@`, unicode spaces and absolute paths.
#[must_use]
pub fn resolve_to_cwd(file_path: &str, cwd: &str) -> String {
    let normalized = normalize_input(file_path);
    // `resolvePath` normalizes the base with the default options: no `@` stripping, no unicode
    // space folding, and `~` expansion. A base of `@/work` is therefore a directory whose name
    // starts with `@`, not the caller's file prefix.
    let base = expand_tilde(cwd).unwrap_or_else(|| cwd.to_owned());
    let path = Path::new(&normalized);
    let joined = if path.is_absolute() {
        normalize_lexically(path)
    } else {
        normalize_lexically(&Path::new(&base).join(path))
    };
    // `path.resolve` always answers with an absolute path, so a relative base is resolved against
    // the process's working directory.
    let absolute = match joined.is_absolute() {
        true => joined,
        false => match std::env::current_dir() {
            Ok(current) => normalize_lexically(&current.join(joined)),
            Err(_) => joined,
        },
    };
    absolute.to_string_lossy().into_owned()
}

/// Resolves a path to read, trying the macOS spellings of a screenshot's name when the exact path
/// is missing.
///
/// The exact path wins even when a variant also exists: the user's spelling is what they meant, and
/// the variants only recover from a name the shell or a chat client rewrote.
#[must_use]
pub fn resolve_read_path(file_path: &str, cwd: &str) -> String {
    let resolved = resolve_to_cwd(file_path, cwd);
    if path_exists(&resolved) {
        return resolved;
    }
    let screenshot = macos_screenshot_variant(&resolved);
    if screenshot != resolved && path_exists(&screenshot) {
        return screenshot;
    }
    let curly = curly_quote_variant(&resolved);
    if curly != resolved && path_exists(&curly) {
        return curly;
    }
    resolved
}

/// An absolute, lexically folded path: the process's working directory plus `path`.
///
/// This is `node:path.resolve(path)` without a base. Used by the file mutation queue, which needs
/// one key per file that does not depend on how the caller spelled it.
pub(crate) fn resolve_absolute(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(normalize_lexically(path));
    }
    let cwd = std::env::current_dir()?;
    Ok(normalize_lexically(&cwd.join(path)))
}

/// Normalizes the input the way `normalizePath` does with unicode spaces and `@` stripping on.
fn normalize_input(input: &str) -> String {
    let normalized = normalize_unicode_spaces(input);
    let stripped = normalized.strip_prefix('@').unwrap_or(&normalized);
    if let Some(expanded) = expand_tilde(stripped) {
        return expanded;
    }
    if stripped.starts_with("file://") {
        if let Ok(url) = url::Url::parse(stripped) {
            if let Ok(path) = url.to_file_path() {
                return path.to_string_lossy().into_owned();
            }
        }
    }
    stripped.to_owned()
}

/// Expands a leading `~` to the home directory, or `None` when there is nothing to expand.
fn expand_tilde(path: &str) -> Option<String> {
    let home = home_directory()?;
    if path == "~" {
        return Some(home);
    }
    let rest = path.strip_prefix("~/")?;
    Some(Path::new(&home).join(rest).to_string_lossy().into_owned())
}

/// The home directory `os.homedir()` reports.
fn home_directory() -> Option<String> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(variable)
        .ok()
        .filter(|value| !value.is_empty())
}

/// Collapses `.` and `..` without touching the filesystem, as `node:path.resolve` does.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The name macOS gives a screenshot when the caller typed a plain space before `AM`/`PM`.
fn macos_screenshot_variant(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = String::with_capacity(path.len());
    let mut index = 0;
    while index < bytes.len() {
        let hour = bytes.get(index + 1).copied();
        let meridiem = bytes.get(index + 2).copied();
        let eligible = bytes[index] == b' '
            && index + 3 < bytes.len()
            && matches!(hour, Some(b'A' | b'a' | b'P' | b'p'))
            && matches!(meridiem, Some(b'M' | b'm'))
            && bytes[index + 3] == b'.';
        if eligible {
            out.push(NARROW_NO_BREAK_SPACE);
            out.push_str(&path[index + 1..index + 3]);
            out.push('.');
            index += 4;
            continue;
        }
        let character = path[index..].chars().next().expect("inside the string");
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// The name macOS gives a screenshot whose French title has a curly apostrophe.
fn curly_quote_variant(path: &str) -> String {
    path.replace('\'', &RIGHT_SINGLE_QUOTE.to_string())
}
