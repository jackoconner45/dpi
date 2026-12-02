// Changelog entries, version comparison and the link rewriting `\/changelog` displays.
//
// The module is three pieces of string work, and each is ported as written rather than through a
// general-purpose parser:
//
//   * [`parse_changelog`] scans `## ` headings and treats everything up to the next one as the
//     entry's content, including the heading itself.
//   * [`normalize_changelog_links`] rewrites relative markdown links so they point at the released
//     tag on GitHub instead of a reader's checkout.
//   * [`compare_versions`] and [`get_new_entries`] decide which entries a starting version has not
//     seen.
//
// ## What is not here
//
// `getChangelogPath` is re-exported from `config.ts`, which this crate does not carry; a caller
// supplies the path instead. That is the module's only import from outside it.
//
// ## Why the path helpers are local
//
// `path.posix` is used for four operations on a URL path (`normalize`, `join`, `basename` and a
// slash check). `std::path` is the host platform's, so on Windows it would split on `\`; the port
// needs the POSIX rules on every platform, and a dozen lines of segment arithmetic is clearer than a
// conditional import. The rules follow Node's `path.posix` exactly, including `..` at the root.

use std::path::Path;

/// The repository the changelog's links point at.
const GITHUB_REPO: &str = "jackoconner45/dpi";

/// The directory the changelog sits in, which a relative link is resolved against.
const CHANGELOG_LINK_BASE_PATH: &str = "crates/dpi-coding-agent";

/// One version's notes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangelogEntry {
    /// Major version.
    pub major: u32,
    /// Minor version.
    pub minor: u32,
    /// Patch version.
    pub patch: u32,
    /// The notes, heading included, trimmed.
    pub content: String,
}

impl ChangelogEntry {
    /// The dot-separated version text.
    #[must_use]
    pub fn version(&self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// `v1.2.3` from a version string or an entry, without doubling an existing `v`.
fn normalize_tag(version: &str) -> String {
    if version.starts_with('v') {
        version.to_owned()
    } else {
        format!("v{version}")
    }
}

/// Parses a `CHANGELOG.md`.
///
/// A file that does not exist, or cannot be read, yields no entries: the original catches the read
/// error because an unreadable changelog must not stop startup.
#[must_use]
pub fn parse_changelog(path: &Path) -> Vec<ChangelogEntry> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_changelog_text(&content)
}

/// The `CHANGELOG.md` this build ships.
///
/// The original resolves `getChangelogPath()` from `getPackageDir()`: `DPI_PACKAGE_DIR` when set,
/// else the directory the installed package lives in. The port's package assets live beside the
/// crate, so the file it ships is the fallback - a `cargo build` has no `package.json` to find, and
/// reading the working directory's would show a random project's changelog.
#[must_use]
pub fn changelog_path() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("DPI_PACKAGE_DIR").filter(|value| !value.is_empty()) {
        let path = Path::new(&dir).join("CHANGELOG.md");
        if path.is_file() {
            return Some(path);
        }
    }
    let bundled = Path::new(env!("CARGO_MANIFEST_DIR")).join("CHANGELOG.md");
    bundled.is_file().then_some(bundled)
}

/// Parses changelog text, which is what [`parse_changelog`] does once the file is in memory.
///
/// Separate so that a caller holding the text (and a test) does not need a file.
#[must_use]
pub fn parse_changelog_text(content: &str) -> Vec<ChangelogEntry> {
    let mut entries = Vec::new();
    let mut current_lines: Vec<&str> = Vec::new();
    let mut current_version: Option<(u32, u32, u32)> = None;

    for line in content.split('\n') {
        if line.starts_with("## ") {
            if let Some((major, minor, patch)) = current_version
                && !current_lines.is_empty()
            {
                entries.push(ChangelogEntry {
                    major,
                    minor,
                    patch,
                    content: current_lines.join("\n").trim().to_owned(),
                });
            }

            if let Some(version) = parse_heading_version(line) {
                current_version = Some(version);
                current_lines = vec![line];
            } else {
                current_version = None;
                current_lines.clear();
            }
        } else if current_version.is_some() {
            current_lines.push(line);
        }
    }

    if let Some((major, minor, patch)) = current_version
        && !current_lines.is_empty()
    {
        entries.push(ChangelogEntry {
            major,
            minor,
            patch,
            content: current_lines.join("\n").trim().to_owned(),
        });
    }

    entries
}

/// The version in a `## [1.2.3]` heading, when the heading carries one.
///
/// The original's regex is unanchored, so a heading with text before the number still matches; the
/// scan here starts at the heading marker and looks for the first `digits.digits.digits`.
fn parse_heading_version(line: &str) -> Option<(u32, u32, u32)> {
    let rest = line.strip_prefix("##")?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('[').unwrap_or(rest);
    let bytes = rest.as_bytes();
    let mut cursor = 0usize;
    let mut parts = [0u32; 3];
    for (slot, part) in parts.iter_mut().enumerate() {
        let start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor == start {
            return None;
        }
        *part = rest[start..cursor].parse().ok()?;
        if slot < 2 {
            if bytes.get(cursor) != Some(&b'.') {
                return None;
            }
            cursor += 1;
        }
    }
    // An optional closing bracket is the only thing the original requires after the number.
    Some((parts[0], parts[1], parts[2]))
}

/// Compares two entries: a negative number when `left` is older, zero when equal, positive when
/// newer.
#[must_use]
pub fn compare_versions(left: &ChangelogEntry, right: &ChangelogEntry) -> i64 {
    if left.major != right.major {
        return i64::from(left.major) - i64::from(right.major);
    }
    if left.minor != right.minor {
        return i64::from(left.minor) - i64::from(right.minor);
    }
    i64::from(left.patch) - i64::from(right.patch)
}

/// The entries newer than `last_version`, or `None` when the string has no `major.minor.patch` to
/// compare against.
///
/// Only the leading three numbers are read, so a prerelease such as `0.1.5-20261020.7` counts as
/// `0.1.5`: its notes were already shown by the release it precedes.
#[must_use]
pub fn get_new_entries(
    entries: &[ChangelogEntry],
    last_version: &str,
) -> Option<Vec<ChangelogEntry>> {
    let (major, minor, patch) = leading_version(last_version.trim())?;
    let last = ChangelogEntry {
        major,
        minor,
        patch,
        content: String::new(),
    };
    Some(
        entries
            .iter()
            .filter(|entry| compare_versions(entry, &last) > 0)
            .cloned()
            .collect(),
    )
}

/// `^v?(\d+)\.(\d+)\.(\d+)`: the first three numbers of a version string.
fn leading_version(text: &str) -> Option<(u32, u32, u32)> {
    let text = text.strip_prefix('v').unwrap_or(text);
    let bytes = text.as_bytes();
    let mut cursor = 0usize;
    let mut parts = [0u32; 3];
    for (slot, part) in parts.iter_mut().enumerate() {
        let start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor == start {
            return None;
        }
        *part = text[start..cursor].parse().ok()?;
        if slot < 2 {
            if bytes.get(cursor) != Some(&b'.') {
                return None;
            }
            cursor += 1;
        }
    }
    Some((parts[0], parts[1], parts[2]))
}

/// Rewrites every inline markdown link so a repository-relative target points at `version`'s tag.
///
/// Images are left as images: only the target between `](` and the closing `)` changes.
#[must_use]
pub fn normalize_changelog_links(markdown: &str, version: &str) -> String {
    let tag = normalize_tag(version);
    let mut out = String::with_capacity(markdown.len());
    let mut cursor = 0usize;

    while cursor < markdown.len() {
        match match_inline_link(markdown, cursor) {
            Some(link) => {
                out.push_str(&markdown[cursor..link.start]);
                out.push_str(&markdown[link.start..link.target_start]);
                out.push_str(&normalize_link_target(&link.target, &tag));
                out.push_str(&markdown[link.target_end..link.end]);
                cursor = link.end;
            }
            None => {
                let character = markdown[cursor..]
                    .chars()
                    .next()
                    .expect("the cursor is on a character boundary before the end");
                out.push(character);
                cursor += character.len_utf8();
            }
        }
    }

    out
}

/// One matched inline link: where it starts and ends, and where its target sits inside it.
struct InlineLink {
    start: usize,
    end: usize,
    target_start: usize,
    target_end: usize,
    target: String,
}

/// `(!?\[[^\]\n]+\]\()([^\s)]+)((?:\s+[^)]*)?\))`, matched at `from`.
///
/// The three groups are the prefix (including the opening parenthesis), the target and the suffix.
/// The scan mirrors the regex's backtracking: the target runs to the first space or `)`, and the
/// suffix is either `)` or whitespace up to the next `)`.
fn match_inline_link(text: &str, from: usize) -> Option<InlineLink> {
    let bytes = text.as_bytes();
    let open = match bytes.get(from) {
        Some(b'!') if bytes.get(from + 1) == Some(&b'[') => from + 1,
        Some(b'[') => from,
        _ => return None,
    };

    // `[^\]\n]+` then `](`.
    let mut cursor = open + 1;
    while cursor < bytes.len() && bytes[cursor] != b']' && bytes[cursor] != b'\n' {
        cursor += 1;
    }
    if cursor == open + 1 || bytes.get(cursor) != Some(&b']') {
        return None;
    }
    if bytes.get(cursor + 1) != Some(&b'(') {
        return None;
    }

    // `[^\s)]+`: the target.
    let target_start = cursor + 2;
    let mut target_end = target_start;
    while target_end < bytes.len() {
        let character = text[target_end..].chars().next()?;
        if character == ')' || is_js_whitespace(character) {
            break;
        }
        target_end += character.len_utf8();
    }
    if target_end == target_start {
        return None;
    }

    // `(?:\s+[^)]*)?\)`.
    let end = if bytes.get(target_end) == Some(&b')') {
        target_end + 1
    } else {
        let mut suffix = target_end;
        while suffix < bytes.len() {
            let character = text[suffix..].chars().next()?;
            if !is_js_whitespace(character) {
                break;
            }
            suffix += character.len_utf8();
        }
        if suffix == target_end {
            return None;
        }
        let mut close = suffix;
        while close < bytes.len() && bytes[close] != b')' {
            close += 1;
        }
        if close >= bytes.len() {
            return None;
        }
        close + 1
    };

    Some(InlineLink {
        start: from,
        end,
        target_start,
        target_end,
        target: text[target_start..target_end].to_owned(),
    })
}

/// JavaScript's `\s`: the ECMAScript whitespace and line-terminator set.
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'..='\u{000d}'
            | ' '
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// One link target, rewritten for the given tag.
fn normalize_link_target(target: &str, tag: &str) -> String {
    let repo_url = format!("https://github.com/{GITHUB_REPO}");
    let mut canonical = target.to_owned();

    // The repository was renamed; old links must not 404.
    for legacy_host in ["badlogic", "earendil-works"] {
        let prefix = format!("https://github.com/{legacy_host}/dpi-mono");
        if let Some(rest) = canonical.strip_prefix(&prefix)
            && (rest.is_empty() || rest.starts_with('/'))
        {
            canonical = format!("{repo_url}{rest}");
            break;
        }
    }

    // A link to `main` or `master` must point at the released tag instead.
    for route in ["blob", "tree"] {
        for branch in ["main", "master"] {
            let floating = format!("{repo_url}/{route}/{branch}/");
            if let Some(rest) = canonical.strip_prefix(&floating) {
                canonical = format!("{repo_url}/{route}/{tag}/{rest}");
            }
        }
    }

    if canonical.starts_with('#') || canonical.starts_with("//") || has_url_scheme(&canonical) {
        return canonical;
    }

    let (path_part, query, fragment) = split_local_target(&canonical);
    if path_part.is_empty() {
        return canonical;
    }

    let Some(repository_path) = resolve_repository_path(&path_part) else {
        return canonical;
    };

    let route = if is_directory_target(&path_part, &repository_path) {
        "tree"
    } else {
        "blob"
    };
    format!(
        "https://github.com/{GITHUB_REPO}/{route}/{tag}/{}{query}{fragment}",
        encode_uri(&repository_path)
    )
}

/// `^[a-z][a-z0-9+.-]*:`, case-insensitive: a target that already has a scheme is not local.
fn has_url_scheme(target: &str) -> bool {
    let mut characters = target.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    for character in characters {
        if character == ':' {
            return true;
        }
        if !(character.is_ascii_alphanumeric() || matches!(character, '+' | '.' | '-')) {
            return false;
        }
    }
    false
}

/// Splits a local target into its path, query and fragment.
fn split_local_target(target: &str) -> (String, String, String) {
    let hash_index = target.find('#');
    let (before_hash, fragment) = match hash_index {
        Some(index) => (&target[..index], &target[index..]),
        None => (target, ""),
    };
    match before_hash.find('?') {
        Some(index) => (
            before_hash[..index].to_owned(),
            before_hash[index..].to_owned(),
            fragment.to_owned(),
        ),
        None => (before_hash.to_owned(), String::new(), fragment.to_owned()),
    }
}

/// The link target as a path inside the repository, or `None` when it escapes it.
fn resolve_repository_path(target_path: &str) -> Option<String> {
    let normalized_target = target_path.replace('\\', "/");
    let joined = if let Some(absolute) = normalized_target.strip_prefix('/') {
        posix_normalize(absolute.trim_start_matches('/'))
    } else {
        posix_normalize(&posix_join(CHANGELOG_LINK_BASE_PATH, &normalized_target))
    };

    if joined == "." || joined.starts_with("../") || joined == ".." {
        return None;
    }
    Some(joined)
}

/// Whether a link points at a directory: a trailing slash, or a basename with no dot.
fn is_directory_target(original_path: &str, repository_path: &str) -> bool {
    original_path.ends_with('/') || !posix_basename(repository_path).contains('.')
}

/// `path.posix.join`: the segments joined with `/`, empty segments dropped, then normalized.
fn posix_join(base: &str, target: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for segment in base.split('/').chain(target.split('/')) {
        if !segment.is_empty() {
            parts.push(segment);
        }
    }
    let mut joined = parts.join("/");
    // `path.posix.join` concatenates the arguments and then normalizes, so a trailing separator
    // on the last argument survives into the result.
    if !target.is_empty() && target.ends_with('/') {
        joined.push('/');
    }
    posix_normalize(&joined)
}

/// `path.posix.normalize`: `.` and `..` resolved, repeated slashes collapsed, trailing slash
/// dropped except at the root, and an empty path becoming `.`.
fn posix_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let absolute = path.starts_with('/');
    let trailing_separator = path.ends_with('/');

    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if segments.last().is_some_and(|last| *last != "..") {
                    segments.pop();
                } else if !absolute {
                    segments.push("..");
                }
            }
            other => segments.push(other),
        }
    }

    let joined = segments.join("/");
    if joined.is_empty() {
        return if absolute { "/" } else { "." }.to_owned();
    }
    if trailing_separator {
        return format!("{}{joined}/", if absolute { "/" } else { "" });
    }
    format!("{}{joined}", if absolute { "/" } else { "" })
}

/// `path.posix.basename`: the last segment, with trailing slashes ignored.
fn posix_basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(index) => &trimmed[index + 1..],
        None => trimmed,
    }
}

/// `encodeURI`: everything but the unreserved and reserved characters, percent-encoded as UTF-8.
fn encode_uri(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let character = char::from(*byte);
        if character.is_ascii_alphanumeric()
            || matches!(
                character,
                ';' | ','
                    | '/'
                    | '?'
                    | ':'
                    | '@'
                    | '&'
                    | '='
                    | '+'
                    | '$'
                    | '-'
                    | '_'
                    | '.'
                    | '!'
                    | '~'
                    | '*'
                    | '\''
                    | '('
                    | ')'
                    | '#'
            )
        {
            out.push(character);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_are_read_with_or_without_brackets() {
        let entries = parse_changelog_text("## [1.2.3] - 2026-01-01\nnotes\n## 4.5.6\nmore");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].version(), "1.2.3");
        assert_eq!(entries[0].content, "## [1.2.3] - 2026-01-01\nnotes");
        assert_eq!(entries[1].version(), "4.5.6");
    }

    #[test]
    fn a_heading_without_a_version_ends_the_previous_entry() {
        let entries = parse_changelog_text("## 1.0.0\nnotes\n## Unreleased\nother");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].version(), "1.0.0");
    }

    #[test]
    fn a_relative_link_becomes_a_blob_url_at_the_tag() {
        assert_eq!(
            normalize_changelog_links("see [docs](docs/usage.md#setup)", "1.2.3"),
            "see [docs](https://github.com/jackoconner45/dpi/blob/v1.2.3/crates/dpi-coding-agent/docs/usage.md#setup)"
        );
    }

    #[test]
    fn a_directory_link_becomes_a_tree_url() {
        assert_eq!(
            normalize_changelog_links("[dir](docs/)", "1.2.3"),
            "[dir](https://github.com/jackoconner45/dpi/tree/v1.2.3/crates/dpi-coding-agent/docs/)"
        );
    }

    #[test]
    fn a_floating_branch_link_is_pinned_to_the_tag() {
        assert_eq!(
            normalize_changelog_links(
                "[x](https://github.com/jackoconner45/dpi/blob/main/README.md)",
                "1.2.3"
            ),
            "[x](https://github.com/jackoconner45/dpi/blob/v1.2.3/README.md)"
        );
    }

    #[test]
    fn a_traversing_local_link_still_resolves_inside_the_repository() {
        // `path.posix.join` resolves the `..` against the changelog's directory first, so a target
        // two levels up still lands in the repository root rather than escaping it.
        assert_eq!(
            normalize_changelog_links("[x](../../outside.md)", "1.0.0"),
            "[x](https://github.com/jackoconner45/dpi/blob/v1.0.0/outside.md)"
        );
    }

    #[test]
    fn versions_compare_by_major_then_minor_then_patch() {
        let entry = |major, minor, patch| ChangelogEntry {
            major,
            minor,
            patch,
            content: String::new(),
        };
        assert!(compare_versions(&entry(0, 10, 0), &entry(0, 9, 0)) > 0);
        assert!(compare_versions(&entry(1, 0, 0), &entry(0, 99, 99)) > 0);
        assert_eq!(compare_versions(&entry(1, 2, 3), &entry(1, 2, 3)), 0);
    }

    #[test]
    fn a_prerelease_counts_as_its_leading_release() {
        let entries = parse_changelog_text("## 0.1.5\nnotes\n## 0.1.4\nold");
        let new = get_new_entries(&entries, "v0.1.5-20261020.7").expect("a comparable version");
        assert!(new.is_empty(), "0.1.5 is old news for 0.1.5-x");
        assert_eq!(get_new_entries(&entries, "nonsense"), None);
    }
}
