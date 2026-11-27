// The current user's home directory, matching `node:os.homedir()`.
//
// Two callers need it and they need the same answer: `~/` expansion in the autocomplete provider and
// the `~/...` shortening of image paths in the text fallback. `HOME` first, then the passwd entry,
// which is what Node falls back to: a process started without `HOME` (a daemon, or `env -u HOME`)
// still resolves `~` in the original, so it must here too.

/// The current user's home directory, or an empty string when neither source answers.
pub fn home_dir() -> String {
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return home;
        }
    }
    passwd_home().unwrap_or_default()
}

/// Read the current user's home directory out of `/etc/passwd`.
///
/// The lookup keys on the effective uid, the same identity `os.homedir()` resolves. Only the
/// POSIX form is handled; other platforms keep the `HOME` result.
fn passwd_home() -> Option<String> {
    #[cfg(unix)]
    {
        let uid = effective_uid()?;
        let contents = std::fs::read_to_string("/etc/passwd").ok()?;
        for line in contents.lines() {
            // name:passwd:uid:gid:gecos:home:shell - the home field is the sixth.
            let fields: Vec<&str> = line.split(':').collect();
            if fields.len() >= 6 && fields[2].parse::<u32>() == Ok(uid) {
                let home = fields[5];
                if !home.is_empty() {
                    return Some(home.to_string());
                }
            }
        }
    }
    None
}

/// The effective uid, read from `/proc/self/status` to avoid a libc dependency.
#[cfg(unix)]
fn effective_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            // real, effective, saved, filesystem - the effective id is the second.
            let mut fields = rest.split_whitespace();
            fields.next()?;
            return fields.next()?.parse().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_is_an_absolute_directory_when_configured() {
        // The crate cannot unset `HOME` for other threads, so this only checks the common path: a
        // configured home is returned verbatim, never expanded or normalized.
        let home = home_dir();
        if std::env::var("HOME").is_ok_and(|configured| !configured.is_empty()) {
            assert_eq!(home, std::env::var("HOME").expect("HOME"));
        }
        assert!(!home.ends_with("//"));
    }

    #[test]
    fn the_passwd_entry_names_an_absolute_home() {
        let Some(home) = passwd_home() else {
            return;
        };
        assert!(home.starts_with('/'));
    }
}
