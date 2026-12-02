/// `fileURLToPath` failure (Node throws); callers keep the original string.
#[derive(Clone, Copy, Debug)]
pub struct FileUrlError;

// `node:url` `fileURLToPath`, as dpi-env uses it for `file://` paths (`RemoteExecutionEnv`, `NodeExecutionEnv`).
//
// Returns `Err(FileUrlError)` for anything Node would throw on (non-`file:` scheme, non-local host, malformed percent-encoding,
// a Windows drive without a root); callers keep the original string, as dpi-env does. Percent-encoded UTF-8 is decoded.

/// `fileURLToPath(url, { windows })`.
pub fn file_url_to_path(url: &str, windows: bool) -> Result<String, FileUrlError> {
    let rest = url.strip_prefix("file://").ok_or(FileUrlError)?;
    // host = up to first `/`
    let (host, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host = percent_decode(host)?;
    let path = percent_decode(path)?;
    if windows {
        // UNC `file://server/share` → `\\server\share`
        if !host.is_empty() && host != "localhost" {
            let share = path.trim_start_matches('/').replace('/', "\\");
            return Ok(format!("\\\\{host}\\{share}"));
        }
        let p = path.replace('/', "\\");
        // `/C:\x` or `/C:/x` → `C:\x`
        let bytes = p.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'\\'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            return Ok(p[1..].to_string());
        }
        if bytes.len() == 2 && bytes[0] == b'\\' && bytes[1].is_ascii_alphabetic() {
            // `file:///C` drive without root: Node rejects.
            return Err(FileUrlError);
        }
        Ok(p)
    } else {
        if !host.is_empty() && host != "localhost" {
            return Err(FileUrlError);
        }
        Ok(path)
    }
}

fn percent_decode(s: &str) -> Result<String, FileUrlError> {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(FileUrlError);
            }
            let hi = hex_val(bytes[i + 1]).ok_or(FileUrlError)?;
            let lo = hex_val(bytes[i + 2]).ok_or(FileUrlError)?;
            out.push(hi * 16 + lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| FileUrlError)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_url_posix() {
        assert_eq!(
            file_url_to_path("file:///etc/hosts", false).unwrap(),
            "/etc/hosts"
        );
        assert_eq!(file_url_to_path("file:///a%20b", false).unwrap(), "/a b");
        assert!(file_url_to_path("http://x/y", false).is_err());
        assert!(file_url_to_path("file://host/x", false).is_err());
    }
}
