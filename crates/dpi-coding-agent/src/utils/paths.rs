// Comparing, normalizing and displaying filesystem paths.
//
// `utils/paths.ts`. Three concerns, and the port keeps them apart the way the original does:
//
//   * **Comparison.** `getPathComparisonKey` resolves a path and case-folds it on Windows, so
//     `c:\Users` and `C:\Users` compare equal. [`PathPlatform`] is the host's rules, passed in
//     rather than read from `process.platform`, so a test can simulate Windows.
//   * **Normalization.** `normalizePath`/`resolvePath` fold unicode spaces, a leading `@`, `~`,
//     `file:` URLs and Git-Bash drive paths into something the host can open. The lexical fold is
//     `node:path.resolve`'s and lives in [`crate::path_utils`], which `core/tools/path-utils.ts`
//     already needed; this module owns the options the original gives the callers that pass more.
//   * **Display.** `shortenHomePath` and `formatPathRelativeToCwdOrAbsolute` turn an absolute path
//     into the short form a footer or a tool result shows.
//
// ## Not ported
//
// `markPathIgnoredByCloudSync` shells out to `xattr`/`setfattr` to tag a path Dropbox/iCloud should
// skip. It is three `spawnSync` calls with no logic of its own, and the tag names are the whole
// module; a caller that needs it has the process helpers already.
//
// `getFileRevision` is ported: it is the `dev:ino:size:mtimeNs:ctimeNs` string `auth-storage.ts`
// compares to notice a file changed underneath it.

use std::path::{Component, Path, PathBuf};

/// The path rules a comparison uses: `node:path`'s `posix` or `win32` API.
///
/// The original picks one from `process.platform` at call time. Here it is a parameter, because the
/// crate does not read the host's platform and a test that records the Windows answer needs to ask
/// for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathPlatform {
    /// `node:path.posix`: `/` separator, case-sensitive.
    Posix,
    /// `node:path.win32`: `\` separator, case-insensitive.
    Windows,
}

/// What [`normalize_path`] is allowed to change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathInputOptions {
    /// Trim leading and trailing whitespace first.
    pub trim: bool,
    /// Expand a leading `~`. Defaults to `true`, as `options.expandTilde ?? true` does.
    pub expand_tilde: Option<bool>,
    /// The home directory a `~` expands to. `None` reads `HOME`/`USERPROFILE`.
    pub home_dir: Option<String>,
    /// Strip a leading `@`, the CLI's `@file` prefix.
    pub strip_at_prefix: bool,
    /// Fold the unicode space variants `U+00A0`, `U+2000..=U+200A`, `U+202F`, `U+205F` and
    /// `U+3000` to `' '`.
    pub normalize_unicode_spaces: bool,
}

/// The unicode spaces a path can acquire by being copied out of a document or a file manager.
const UNICODE_SPACES: [char; 14] = [
    '\u{A0}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}',
    '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{202F}', '\u{205F}',
];

/// The last unicode space, kept apart only because the array above lists the range literally.
const UNICODE_SPACE_TAIL: char = '\u{3000}';

/// `canonicalizePath`: the real path with symlinks followed, or the input when resolution fails.
///
/// Resolution fails for a path that does not exist yet, which is why the original answers the raw
/// path rather than throwing.
#[must_use]
pub fn canonicalize_path(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|resolved| resolved.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_owned())
}

/// `getPathComparisonKey`: the resolved path, case-folded on Windows.
///
/// For comparison only: never for display or for opening.
#[must_use]
pub fn get_path_comparison_key(path: &str, platform: PathPlatform) -> String {
    let resolved = normalize_lexically(&absolute(path, platform));
    match platform {
        PathPlatform::Posix => resolved,
        // `node:path.win32.resolve` answers with backslashes, so a `/`-spelled path is normalized to
        // that spelling before the case fold; comparing the two spellings directly would make
        // `/a/b` a stranger of `\a\b`.
        PathPlatform::Windows => resolved.replace('/', "\\").to_lowercase(),
    }
}

/// `pathsEqual`: whether both paths name the same location.
#[must_use]
pub fn paths_equal(left: &str, right: &str, platform: PathPlatform) -> bool {
    get_path_comparison_key(left, platform) == get_path_comparison_key(right, platform)
}

/// `isPathWithin`: whether `child` is `parent` or inside it.
#[must_use]
pub fn is_path_within(parent: &str, child: &str, platform: PathPlatform) -> bool {
    let parent_key = get_path_comparison_key(parent, platform);
    let child_key = get_path_comparison_key(child, platform);
    if child_key == parent_key {
        return true;
    }
    // A filesystem root already ends with its separator, and appending another would compare
    // `c:\\` against `c:\\child` - a prefix test that still works, but the original avoids the
    // double separator, so the rule is kept visible.
    let separator = match platform {
        PathPlatform::Posix => '/',
        PathPlatform::Windows => '\\',
    };
    let prefix = if parent_key.ends_with(separator) {
        parent_key
    } else {
        format!("{parent_key}{separator}")
    };
    child_key.starts_with(&prefix)
}

/// `shortenHomePath`: replace a leading home directory with `~`. A relative path is unchanged.
#[must_use]
pub fn shorten_home_path(path: &str, home_dir: &str, platform: PathPlatform) -> String {
    if home_dir.is_empty()
        || !is_absolute(path, platform)
        || !is_path_within(home_dir, path, platform)
    {
        return path.to_owned();
    }
    let relative = relative_path_between(home_dir, path, platform);
    if relative.is_empty() {
        "~".to_owned()
    } else {
        format!("~{separator}{relative}", separator = separator(platform))
    }
}

/// `getFileRevision`: a comparable revision string, or `None` when the file cannot be read.
///
/// The members are `dev:ino:size:mtimeNs:ctimeNs`, which is what `auth-storage.ts` compares. Unix
/// exposes all four through `MetadataExt`; Windows has no inode or nanosecond ctime, so the value is
/// the same fields where the platform provides them and `0` where it does not. A caller comparing
/// revisions on Windows still sees `size` and `mtime`, which is what changes there.
#[must_use]
pub fn get_file_revision(path: &str) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!(
            "{}:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.size(),
            metadata.mtime_nsec(),
            metadata.ctime_nsec()
        ))
    }
    #[cfg(not(unix))]
    {
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_nanos() as u64);
        Some(format!("0:0:{}:{modified}:0", metadata.len()))
    }
}

/// `isLocalPath`: whether the value is a filesystem path rather than a package source.
///
/// `file:` URLs count as local: `resolvePath` handles them.
#[must_use]
pub fn is_local_path(value: &str) -> bool {
    let trimmed = value.trim();
    !(trimmed.starts_with("npm:")
        || trimmed.starts_with("git:")
        || trimmed.starts_with("github:")
        || trimmed.starts_with("http:")
        || trimmed.starts_with("https:")
        || trimmed.starts_with("ssh:")
        || trimmed.starts_with("builtin:"))
}

/// `normalizeWindowsShellPath`: a Git Bash, MSYS, Cygwin or WSL drive path as Windows accepts it.
///
/// `/mnt/c/Users`, `/cygdrive/c/Users` and `/c/Users` all become `C:\Users`. A path with no leading
/// `/`, with `//` (a UNC path), or with a backslash already is returned unchanged.
#[must_use]
pub fn normalize_windows_shell_path(file_path: &str) -> String {
    if !file_path.starts_with('/') || file_path.starts_with("//") || file_path.contains('\\') {
        return file_path.to_owned();
    }
    let Some(matched) = split_windows_shell_path(file_path) else {
        return file_path.to_owned();
    };
    let (drive, rest) = matched;
    let suffix = rest.replace('/', "\\");
    format!("{}:\\{}", drive.to_uppercase(), suffix)
}

/// Splits `/mnt/c/rest`, `/cygdrive/c/rest` or `/c/rest` into the drive letter and the rest.
fn split_windows_shell_path(file_path: &str) -> Option<(char, &str)> {
    let body = if let Some(rest) = file_path.strip_prefix("/mnt/") {
        rest
    } else if let Some(rest) = file_path.strip_prefix("/cygdrive/") {
        rest
    } else {
        &file_path[1..]
    };
    let mut characters = body.chars();
    let drive = characters.next()?;
    if !drive.is_ascii_alphabetic() {
        return None;
    }
    let rest = characters.as_str();
    match rest.strip_prefix('/') {
        Some(tail) => Some((drive, tail)),
        None if rest.is_empty() => Some((drive, "")),
        // `/foo` is not a drive path: the segment after the letter must be the end or a `/`.
        None => None,
    }
}

/// `normalizePath`: fold the options into a path the host can open.
#[must_use]
pub fn normalize_path(input: &str, options: &PathInputOptions) -> String {
    let mut normalized = if options.trim {
        input.trim().to_owned()
    } else {
        input.to_owned()
    };
    if options.normalize_unicode_spaces {
        normalized = UNICODE_SPACES
            .iter()
            .copied()
            .chain(std::iter::once(UNICODE_SPACE_TAIL))
            .fold(normalized, |text, space| text.replace(space, " "));
    }
    if options.strip_at_prefix {
        normalized = normalized
            .strip_prefix('@')
            .unwrap_or(&normalized)
            .to_owned();
    }
    if cfg!(windows) {
        normalized = normalize_windows_shell_path(&normalized);
    }

    if options.expand_tilde.unwrap_or(true) {
        let home = options
            .home_dir
            .clone()
            .or_else(home_directory)
            .unwrap_or_default();
        if normalized == "~" {
            return home;
        }
        let tilde_prefix = if cfg!(windows) { "~\\" } else { "~/" };
        if normalized.starts_with(tilde_prefix) {
            return Path::new(&home)
                .join(&normalized[2..])
                .to_string_lossy()
                .into_owned();
        }
    }

    if normalized.starts_with("file://") {
        if let Ok(url) = url::Url::parse(&normalized) {
            if let Ok(path) = url.to_file_path() {
                return path.to_string_lossy().into_owned();
            }
        }
    }

    normalized
}

/// `resolvePath`: [`normalize_path`] then `node:path.resolve`.
///
/// The base directory is a parameter rather than `process.cwd()`: `docs/PLAN.md` keeps the working
/// directory out of a library, and every ported caller has one.
#[must_use]
pub fn resolve_path(input: &str, base_dir: &str, options: &PathInputOptions) -> String {
    let normalized = normalize_path(input, options);
    let normalized_base = normalize_path(base_dir, &PathInputOptions::default());
    let platform = host_path_platform();
    let joined = if is_absolute(&normalized, platform) {
        PathBuf::from(normalized)
    } else {
        PathBuf::from(normalized_base).join(normalized)
    };
    normalize_lexically(&absolute(joined.to_string_lossy().as_ref(), platform))
}

/// `getCwdRelativePath`: the path relative to `cwd`, or `None` when it is outside it.
///
/// `"."` is the cwd itself.
#[must_use]
pub fn get_cwd_relative_path(file_path: &str, cwd: &str) -> Option<String> {
    let platform = host_path_platform();
    let resolved_cwd = resolve_path(cwd, cwd, &PathInputOptions::default());
    let resolved = resolve_path(file_path, &resolved_cwd, &PathInputOptions::default());
    let relative = relative_path_between(&resolved_cwd, &resolved, platform);
    let inside = relative.is_empty()
        || !is_absolute(&relative, platform)
            && relative != ".."
            && !relative.starts_with(&format!("..{}", separator(platform)));
    if inside {
        Some(if relative.is_empty() {
            ".".to_owned()
        } else {
            relative
        })
    } else {
        None
    }
}

/// `formatPathRelativeToCwdOrAbsolute`: the cwd-relative path, or the absolute one, with `/`.
#[must_use]
pub fn format_path_relative_to_cwd_or_absolute(file_path: &str, cwd: &str) -> String {
    let absolute_path = resolve_path(file_path, cwd, &PathInputOptions::default());
    let chosen = get_cwd_relative_path(&absolute_path, cwd).unwrap_or(absolute_path);
    chosen.replace(separator(host_path_platform()), "/")
}

/// The path separator for a platform, as `node:path`'s `sep` is.
#[must_use]
pub fn separator(platform: PathPlatform) -> char {
    match platform {
        PathPlatform::Posix => '/',
        PathPlatform::Windows => '\\',
    }
}

/// The platform this build runs on, which is the only one `process.platform` could name here.
#[must_use]
pub fn host_path_platform() -> PathPlatform {
    if cfg!(windows) {
        PathPlatform::Windows
    } else {
        PathPlatform::Posix
    }
}

/// Whether a path is absolute under a platform's rules.
fn is_absolute(path: &str, platform: PathPlatform) -> bool {
    match platform {
        PathPlatform::Posix => Path::new(path).is_absolute(),
        // `node:path.win32.isAbsolute` also accepts `/foo` and `\foo`, a drive-relative path.
        PathPlatform::Windows => {
            path.starts_with('\\')
                || path.starts_with('/')
                || (path.len() >= 3 && path.as_bytes()[1] == b':' && {
                    let drive = path.as_bytes()[0];
                    drive.is_ascii_alphabetic()
                })
        }
    }
}

/// Makes a path absolute against the process's own directory.
///
/// Comparison keys must be absolute, and the original resolves against the host's cwd. This is the
/// one place the crate reads it, and only when a caller asked for a comparison key of a relative
/// path - there is nothing else to resolve it against.
fn absolute(path: &str, platform: PathPlatform) -> PathBuf {
    let candidate = PathBuf::from(path);
    if is_absolute(path, platform) {
        return candidate;
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(candidate),
        Err(_) => candidate,
    }
}

/// `node:path.relative`: the path from `from` to `to`, with no base when they are equal.
fn relative_path_between(from: &str, to: &str, _platform: PathPlatform) -> String {
    let from_path = Path::new(from);
    let to_path = Path::new(to);
    if from_path == to_path {
        return String::new();
    }
    let Ok(relative) = pathdiff(from_path, to_path) else {
        return to.to_owned();
    };
    relative.to_string_lossy().into_owned()
}

/// The relative path between two absolute paths, computed segment-wise.
///
/// `std` has no counterpart to `node:path.relative`, and the port only needs the answer for two
/// paths that may share ancestors, so the implementation is the shared-prefix walk the original's
/// algorithm reduces to for absolute paths.
fn pathdiff(from: &Path, to: &Path) -> Result<PathBuf, ()> {
    let from_components: Vec<Component<'_>> = from.components().collect();
    let to_components: Vec<Component<'_>> = to.components().collect();
    if !from.is_absolute() || !to.is_absolute() {
        return Err(());
    }
    let shared = from_components
        .iter()
        .zip(to_components.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let mut result = PathBuf::new();
    for _ in shared..from_components.len() {
        result.push("..");
    }
    for component in &to_components[shared..] {
        result.push(component.as_os_str());
    }
    Ok(result)
}

/// Collapses `.` and `..` without touching the filesystem, as `node:path.resolve` does.
fn normalize_lexically(path: &Path) -> String {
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
    out.to_string_lossy().into_owned()
}

/// The home directory `os.homedir()` reports: `HOME`, else `USERPROFILE` on Windows.
fn home_directory() -> Option<String> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(variable)
        .ok()
        .filter(|value| !value.is_empty())
}

/// A directory's entries, named and typed, in `fs.readdirSync` order: names sorted byte by byte.
///
/// Node sorts a directory's names as UTF-16 code units (libuv's `alphasort`), not in filesystem order.
/// This compares the OS string, which is UTF-8 bytes on Unix; ASCII names, which every real skill,
/// theme, template and extension has, sort the same either way. A non-ASCII name is compared as UTF-8
/// rather than UTF-16, the one difference from Node.
///
/// The error is the directory read's, as a thrown `readdirSync` would be. An entry whose type cannot be
/// read is skipped; the original would still list it, but no caller here acts on such an entry.
pub fn sorted_dir_entries(dir: &Path) -> std::io::Result<Vec<(String, std::fs::FileType)>> {
    let mut entries: Vec<(std::ffi::OsString, std::fs::FileType)> = std::fs::read_dir(dir)?
        .flatten()
        .filter_map(|entry| Some((entry.file_name(), entry.file_type().ok()?)))
        .collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(entries
        .into_iter()
        .map(|(name, file_type)| (name.to_string_lossy().into_owned(), file_type))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_lists_in_name_order_not_filesystem_order() {
        let root = std::env::temp_dir().join(format!("dpi-paths-entries-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // Created in reverse: a filesystem that returns creation order would answer `zeta`, `mid`, `alpha`.
        for name in ["zeta.txt", "mid.txt", "alpha.txt"] {
            std::fs::write(root.join(name), "").unwrap();
        }
        let names: Vec<String> = sorted_dir_entries(&root)
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["alpha.txt", "mid.txt", "zeta.txt"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn comparison_folds_dots_but_not_case_on_posix() {
        assert_eq!(
            get_path_comparison_key("/a/b/./c/../d", PathPlatform::Posix),
            "/a/b/d"
        );
        assert!(paths_equal("/a/b", "/a/./b", PathPlatform::Posix));
        assert!(!paths_equal("/a/B", "/a/b", PathPlatform::Posix));
    }

    #[test]
    fn windows_comparison_folds_case() {
        assert!(paths_equal("/a/B", "/a/b", PathPlatform::Windows));
    }

    #[test]
    fn within_accepts_the_parent_itself_and_rejects_a_sibling_prefix() {
        assert!(is_path_within("/a/b", "/a/b", PathPlatform::Posix));
        assert!(is_path_within("/a/b", "/a/b/c", PathPlatform::Posix));
        assert!(!is_path_within("/a/b", "/a/bc", PathPlatform::Posix));
    }

    #[test]
    fn the_home_directory_shortens_to_a_tilde() {
        assert_eq!(
            shorten_home_path("/home/u/x", "/home/u", PathPlatform::Posix),
            "~/x"
        );
        assert_eq!(
            shorten_home_path("/home/u", "/home/u", PathPlatform::Posix),
            "~"
        );
        assert_eq!(
            shorten_home_path("/elsewhere", "/home/u", PathPlatform::Posix),
            "/elsewhere"
        );
        assert_eq!(
            shorten_home_path("relative", "/home/u", PathPlatform::Posix),
            "relative"
        );
    }

    #[test]
    fn package_sources_and_urls_are_not_local_paths() {
        for value in [
            "npm:@x/y",
            "git:github.com/a/b",
            "https://x",
            "builtin:bash",
            "ssh://h",
        ] {
            assert!(!is_local_path(value), "{value}");
        }
        for value in ["./x", "~/x", "file:///tmp/x", "x.ts", "@file"] {
            assert!(is_local_path(value), "{value}");
        }
    }

    #[test]
    fn git_bash_drive_paths_become_windows_paths() {
        assert_eq!(
            normalize_windows_shell_path("/mnt/c/Users/x"),
            "C:\\Users\\x"
        );
        assert_eq!(normalize_windows_shell_path("/cygdrive/c/x"), "C:\\x");
        assert_eq!(normalize_windows_shell_path("/c/x"), "C:\\x");
        assert_eq!(normalize_windows_shell_path("/c"), "C:\\");
        // Not drive paths: a UNC path, a backslash path, and a multi-letter segment.
        assert_eq!(normalize_windows_shell_path("//server/x"), "//server/x");
        assert_eq!(normalize_windows_shell_path("C:\\x"), "C:\\x");
        assert_eq!(normalize_windows_shell_path("/home/u"), "/home/u");
    }

    #[test]
    fn normalization_trims_strips_at_and_folds_unicode_spaces() {
        let options = PathInputOptions {
            trim: true,
            strip_at_prefix: true,
            normalize_unicode_spaces: true,
            ..PathInputOptions::default()
        };
        assert_eq!(normalize_path("  @/a\u{00A0}b  ", &options), "/a b");
    }

    #[test]
    fn a_tilde_expands_to_the_supplied_home() {
        let options = PathInputOptions {
            home_dir: Some("/home/u".to_owned()),
            ..PathInputOptions::default()
        };
        assert_eq!(normalize_path("~", &options), "/home/u");
        assert_eq!(normalize_path("~/x", &options), "/home/u/x");
    }

    #[test]
    fn tilde_expansion_can_be_turned_off() {
        let options = PathInputOptions {
            expand_tilde: Some(false),
            home_dir: Some("/home/u".to_owned()),
            ..PathInputOptions::default()
        };
        assert_eq!(normalize_path("~/x", &options), "~/x");
    }

    #[test]
    fn resolve_joins_against_the_supplied_base() {
        assert_eq!(
            resolve_path("x", "/base", &PathInputOptions::default()),
            "/base/x"
        );
        assert_eq!(
            resolve_path("/x", "/base", &PathInputOptions::default()),
            "/x"
        );
        assert_eq!(
            resolve_path("../x", "/base/dir", &PathInputOptions::default()),
            "/base/x"
        );
    }

    #[test]
    fn the_cwd_relative_path_is_none_outside_the_cwd() {
        assert_eq!(
            get_cwd_relative_path("/base/x", "/base"),
            Some("x".to_owned())
        );
        assert_eq!(
            get_cwd_relative_path("/base", "/base"),
            Some(".".to_owned())
        );
        assert_eq!(get_cwd_relative_path("/other/x", "/base"), None);
        assert_eq!(get_cwd_relative_path("/base/../other/x", "/base"), None);
    }

    #[test]
    fn a_relative_display_path_uses_forward_slashes() {
        assert_eq!(
            format_path_relative_to_cwd_or_absolute("/base/a/b", "/base"),
            "a/b"
        );
        assert_eq!(
            format_path_relative_to_cwd_or_absolute("/elsewhere/b", "/base"),
            "/elsewhere/b"
        );
    }

    #[test]
    fn a_missing_file_has_no_revision() {
        assert_eq!(get_file_revision("/nonexistent/dpi/path"), None);
    }
}
