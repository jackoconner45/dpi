// Node `path.posix` / `path.win32` resolution, as `packages/env` uses it for local and remote systems.
//
// dpi-env picks `posix` or `win32` per target (`remotePath`, `NodeExecutionEnv`'s platform). The remote system's rules
// are applied on whatever host this crate runs on, so `std::path` (host-native) is not enough; these reproduce Node's
// `resolve`, `join`, `basename`, `is_absolute`, `normalize`, `dirname`. `std::path` semantics that differ from Node
// (e.g. `..` at root, trailing separators, Windows drive-relative paths) follow Node, since dpi-env's results are
// compared against Node's `node:path` output. UNC roots and drive-relative `C:foo` are supported on `win32`.
//
// Path handling is lexical; it never touches the filesystem.

/// Which path dialect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathDialect {
    /// Node `path.posix`.
    Posix,
    /// Node `path.win32`.
    Win32,
}

impl PathDialect {
    /// Separator.
    pub fn separator(self) -> char {
        match self {
            PathDialect::Posix => '/',
            PathDialect::Win32 => '\\',
        }
    }
}

fn is_sep(dialect: PathDialect, c: char) -> bool {
    match dialect {
        PathDialect::Posix => c == '/',
        PathDialect::Win32 => c == '/' || c == '\\',
    }
}

fn normalize_string(path: &str, allow_above_root: bool, sep: char, dialect: PathDialect) -> String {
    let mut resolved: Vec<String> = Vec::new();
    for part in split_segments(path, dialect) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            match resolved.last() {
                Some(last) if last != ".." => {
                    resolved.pop();
                }
                _ => {
                    if allow_above_root {
                        resolved.push("..".to_string());
                    }
                }
            }
        } else {
            resolved.push(part.to_string());
        }
    }
    let _ = sep;
    resolved.join(&sep.to_string())
}

fn split_segments(path: &str, dialect: PathDialect) -> Vec<&str> {
    if dialect == PathDialect::Posix {
        path.split('/').collect()
    } else {
        path.split(['/', '\\']).collect()
    }
}

/// Node `isAbsolute`.
pub fn is_absolute(dialect: PathDialect, path: &str) -> bool {
    match dialect {
        PathDialect::Posix => path.starts_with('/'),
        PathDialect::Win32 => win32_is_absolute(path),
    }
}

fn win32_is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let c = bytes[0] as char;
    if is_sep(PathDialect::Win32, c) {
        return true;
    }
    // Drive `X:` + separator, or `X:` then... Node: `X:` alone is not absolute; `X:\`/`X:/` is.
    if bytes.len() >= 2 && (bytes[0] as char).is_ascii_alphabetic() && bytes[1] == b':' {
        return bytes.len() >= 3 && is_sep(PathDialect::Win32, bytes[2] as char);
    }
    false
}

/// Node `normalize`.
pub fn normalize(dialect: PathDialect, path: &str) -> String {
    match dialect {
        PathDialect::Posix => posix_normalize(path),
        PathDialect::Win32 => win32_normalize(path),
    }
}

fn posix_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let is_absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut normalized = normalize_string(path, !is_absolute, '/', PathDialect::Posix);
    if normalized.is_empty() {
        if is_absolute {
            return "/".to_string();
        }
        return if trailing {
            "./".to_string()
        } else {
            ".".to_string()
        };
    }
    if trailing {
        normalized.push('/');
    }
    if is_absolute {
        format!("/{normalized}")
    } else {
        normalized
    }
}

fn win32_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    // Device prefix (`C:` or UNC `\\server\share`) is preserved; rest normalized.
    let (device, rest, is_absolute) = win32_split_device(path);
    let trailing = rest.ends_with('/') || rest.ends_with('\\');
    let mut normalized = normalize_string(&rest, !is_absolute, '\\', PathDialect::Win32);
    if normalized.is_empty() && !is_absolute {
        // `C:` + nothing → `C:`; bare `.` → `.`
        if device.is_empty() {
            return if trailing {
                "./".to_string()
            } else {
                ".".to_string()
            };
        }
    }
    if trailing && !normalized.is_empty() {
        normalized.push('\\');
    }
    match (device, is_absolute) {
        (device, true) => {
            let sep = if device.ends_with('\\') { "" } else { "\\" };
            format!("{device}{sep}{normalized}")
        }
        (device, false) => format!("{device}{normalized}"),
    }
}

/// Split a win32 path into `(device, rest, is_absolute)`. `device` is `C:` or `\\server\share`.
fn win32_split_device(path: &str) -> (String, String, bool) {
    let chars: Vec<char> = path.chars().collect();
    if chars.is_empty() {
        return (String::new(), String::new(), false);
    }
    // UNC: `\\server\share`
    if is_sep(PathDialect::Win32, chars[0]) {
        if chars.len() >= 2 && is_sep(PathDialect::Win32, chars[1]) {
            // find server
            let mut j = 2;
            let server_start = j;
            while j < chars.len() && !is_sep(PathDialect::Win32, chars[j]) {
                j += 1;
            }
            if j < chars.len() && j != server_start {
                let server: String = chars[server_start..j].iter().collect();
                let mut k = j;
                while k < chars.len() && is_sep(PathDialect::Win32, chars[k]) {
                    k += 1;
                }
                let share_start = k;
                while k < chars.len() && !is_sep(PathDialect::Win32, chars[k]) {
                    k += 1;
                }
                if k > share_start {
                    let share: String = chars[share_start..k].iter().collect();
                    let device = format!("\\\\{server}\\{share}");
                    let rest: String = chars[k..].iter().collect();
                    let rest = trim_leading_seps(&rest);
                    return (device, rest, true);
                }
            }
        }
        // rooted at `\`
        let rest: String = chars[1..].iter().collect();
        return (String::new(), trim_leading_seps(&rest), true);
    }
    // drive `X:`
    if chars.len() >= 2 && chars[0].is_ascii_alphabetic() && chars[1] == ':' {
        let device: String = chars[0..2].iter().collect();
        let rest: String = chars[2..].iter().collect();
        if !rest.is_empty() && is_sep(PathDialect::Win32, rest.chars().next().unwrap()) {
            return (device, trim_leading_seps(&rest), true);
        }
        return (device, rest, false);
    }
    (String::new(), path.to_string(), false)
}

fn trim_leading_seps(s: &str) -> String {
    s.trim_start_matches(['/', '\\']).to_string()
}

/// Node `join`.
pub fn join(dialect: PathDialect, parts: &[&str]) -> String {
    match dialect {
        PathDialect::Posix => posix_join(parts),
        PathDialect::Win32 => win32_join(parts),
    }
}

fn posix_join(parts: &[&str]) -> String {
    let mut joined: Option<String> = None;
    for part in parts {
        if part.is_empty() {
            continue;
        }
        match &mut joined {
            None => joined = Some((*part).to_string()),
            Some(j) => {
                j.push('/');
                j.push_str(part);
            }
        }
    }
    match joined {
        None => ".".to_string(),
        Some(j) => posix_normalize(&j),
    }
}

fn win32_join(parts: &[&str]) -> String {
    let mut joined: Option<String> = None;
    for part in parts {
        if part.is_empty() {
            continue;
        }
        match &mut joined {
            None => joined = Some((*part).to_string()),
            Some(j) => {
                if !(j.ends_with('/') || j.ends_with('\\')) {
                    j.push('\\');
                }
                j.push_str(part);
            }
        }
    }
    match joined {
        None => ".".to_string(),
        Some(j) => win32_normalize(&j),
    }
}

/// Node `resolve`.
pub fn resolve(dialect: PathDialect, cwd: &str, args: &[&str]) -> String {
    match dialect {
        PathDialect::Posix => posix_resolve(cwd, args),
        PathDialect::Win32 => win32_resolve(cwd, args),
    }
}

fn posix_resolve(cwd: &str, args: &[&str]) -> String {
    let mut resolved_path = String::new();
    let mut resolved_absolute = false;
    // iterate right to left, then cwd
    let total = args.len();
    let mut i = total as isize - 1;
    while i >= -1 && !resolved_absolute {
        let path: &str = if i >= 0 { args[i as usize] } else { cwd };
        i -= 1;
        if path.is_empty() {
            continue;
        }
        resolved_path = format!("{path}/{resolved_path}");
        resolved_absolute = path.starts_with('/');
    }
    let normalized = normalize_string(&resolved_path, !resolved_absolute, '/', PathDialect::Posix);
    if resolved_absolute {
        if normalized.is_empty() {
            "/".to_string()
        } else {
            format!("/{normalized}")
        }
    } else if normalized.is_empty() {
        ".".to_string()
    } else {
        normalized
    }
}

fn win32_resolve(cwd: &str, args: &[&str]) -> String {
    let mut resolved_device = String::new();
    let mut resolved_tail = String::new();
    let mut resolved_absolute = false;
    let total = args.len() as isize;
    let mut i = total - 1;
    while i >= -1 {
        let path: String = if i >= 0 {
            args[i as usize].to_string()
        } else if resolved_device.is_empty() {
            cwd.to_string()
        } else {
            // `=C:` env per-drive cwd; approximated by process cwd then drive root (documented).
            let env = std::env::var(format!("={resolved_device}")).ok();
            env.filter(|v| !v.is_empty())
                .unwrap_or_else(|| cwd.to_string())
        };
        i -= 1;
        if path.is_empty() {
            continue;
        }
        let (device, rest, is_absolute) = win32_split_device(&path);
        if !device.is_empty() {
            if !resolved_device.is_empty() && !device.eq_ignore_ascii_case(&resolved_device) {
                continue;
            }
            resolved_device = device.clone();
        }
        if resolved_absolute {
            if !resolved_device.is_empty() {
                break;
            }
        } else {
            resolved_tail = format!("{}\\{resolved_tail}", rest);
            resolved_absolute = is_absolute;
            if is_absolute && !resolved_device.is_empty() {
                break;
            }
        }
    }
    let tail = normalize_string(&resolved_tail, !resolved_absolute, '\\', PathDialect::Win32);
    if resolved_absolute {
        let sep = if resolved_device.ends_with('\\') {
            ""
        } else {
            "\\"
        };
        if tail.is_empty() {
            format!("{resolved_device}{sep}")
        } else {
            format!("{resolved_device}{sep}{tail}")
        }
    } else if !resolved_device.is_empty() {
        // `C:foo` drive-relative; `C:` + normalized tail
        if tail.is_empty() {
            resolved_device
        } else {
            format!("{resolved_device}{tail}")
        }
    } else if tail.is_empty() {
        ".".to_string()
    } else {
        tail
    }
}

/// Node `basename`.
pub fn basename(dialect: PathDialect, path: &str) -> String {
    let trimmed = trim_trailing_seps(dialect, path);
    if trimmed.is_empty() {
        return String::new();
    }
    let after_root = match dialect {
        PathDialect::Posix => trimmed,
        PathDialect::Win32 => {
            // strip device prefix `C:` / `\\server\share` root
            let (device, rest, _) = win32_split_device(&trimmed);
            let _ = device;
            trim_trailing_seps(dialect, &rest)
        }
    };
    match after_root.rsplit_once(|c| is_sep(dialect, c)) {
        Some((_, last)) => last.to_string(),
        None => after_root.to_string(),
    }
}

fn trim_trailing_seps(dialect: PathDialect, path: &str) -> String {
    let mut end = path.len();
    let bytes = path.as_bytes();
    while end > 0 && is_sep(dialect, bytes[end - 1] as char) {
        end -= 1;
    }
    path[..end].to_string()
}

/// Node `dirname`.
pub fn dirname(dialect: PathDialect, path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let trimmed = trim_trailing_seps(dialect, path);
    match trimmed.rsplit_once(|c| is_sep(dialect, c)) {
        Some((dir, _)) => {
            let dir = trim_trailing_seps(dialect, dir);
            if dir.is_empty() {
                dialect.separator().to_string()
            } else {
                dir.to_string()
            }
        }
        None => ".".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_resolve_basic() {
        assert_eq!(resolve(PathDialect::Posix, "/a/b", &["c"]), "/a/b/c");
        assert_eq!(resolve(PathDialect::Posix, "/a/b", &["/x", "y"]), "/x/y");
        assert_eq!(resolve(PathDialect::Posix, "/a/b", &[".."]), "/a");
        assert_eq!(resolve(PathDialect::Posix, "/", &["..", "x"]), "/x");
        assert_eq!(resolve(PathDialect::Posix, "/a", &[]), "/a");
    }

    #[test]
    fn posix_join_basic() {
        assert_eq!(join(PathDialect::Posix, &["a", "b", "c"]), "a/b/c");
        assert_eq!(join(PathDialect::Posix, &["a", "", "b"]), "a/b");
        assert_eq!(join(PathDialect::Posix, &[]), ".");
    }

    #[test]
    fn basename_basic() {
        assert_eq!(basename(PathDialect::Posix, "/a/b/c.txt"), "c.txt");
        assert_eq!(basename(PathDialect::Posix, "/a/b/"), "b");
    }
}
