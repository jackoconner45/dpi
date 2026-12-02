// Recovering a sandboxed Bun process's environment from `/proc/self/environ`.
//
// `bun/restore-sandbox-env.ts` is a workaround for https://github.com/oven-sh/bun/issues/27802: a
// Bun compiled binary started inside a sandbox (nono on Linux and macOS) sees an empty
// `process.env`, even though the kernel still lists the environment in `/proc/self/environ`. The
// module splits that file on NUL, keeps every entry that has a name before its first `=`, and
// writes the pairs back into `process.env`.
//
// The parse and the two guards are portable; the write is not. Setting the process environment is
// `unsafe` in Rust 2024 (another thread may be reading it) and this crate denies `unsafe`, so
// [`restored_sandbox_env`] answers the map the original would have installed and the caller
// decides what to do with it. On a non-Linux host there is no `/proc/self/environ`; the original's
// `readFileSync` throws and its `catch` ignores that, which is [`restore_sandbox_env`] returning
// `None`.
//
// `packages/ai/src/utils/provider-env.ts` keeps a second copy of the lookup
// (`getBunSandboxEnvValue`), for direct `dpi-ai` consumers that never reach the coding agent's
// entrypoint. It is the same rule with a per-name cache, and it belongs to that package's port.

use std::collections::BTreeMap;

/// The Linux file that still holds a sandboxed process's environment.
pub const PROC_SELF_ENVIRON: &str = "/proc/self/environ";

/// The entries `/proc/self/environ` holds, keyed by name.
///
/// The file is NUL-separated `NAME=value` entries, and a value may itself contain `=`
/// (`FOO=a=b` is `FOO` with the value `a=b`), so only the first `=` splits an entry. An entry with
/// no name (`=value`) or no `=` at all is dropped, as the original's `idx > 0` test does. A
/// repeated name takes its last value, which is what writing into an object does.
///
/// The file is bytes, not text: a name or value that is not UTF-8 is converted lossily rather than
/// dropped, because the alternative is refusing an environment the process already has.
#[must_use]
pub fn parse_sandbox_environ(data: &[u8]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for entry in data.split(|byte| *byte == 0) {
        let Some(index) = entry.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        if index == 0 {
            continue;
        }
        let name = String::from_utf8_lossy(&entry[..index]).into_owned();
        let value = String::from_utf8_lossy(&entry[index + 1..]).into_owned();
        out.insert(name, value);
    }
    out
}

/// The environment to restore, or `None` when the guards say there is nothing to fix.
///
/// The guards are the original's, in its order: only a Bun runtime can hit the bug, and a process
/// whose environment already has entries does not need the file. `current` is the environment the
/// process has now; the answer is the map the caller would replace it with.
#[must_use]
pub fn restored_sandbox_env(
    is_bun: bool,
    current: &BTreeMap<String, String>,
    environ: &[u8],
) -> Option<BTreeMap<String, String>> {
    if !is_bun || !current.is_empty() {
        return None;
    }
    Some(parse_sandbox_environ(environ))
}

/// [`restored_sandbox_env`] with `/proc/self/environ` read here, as the original reads it.
///
/// An unreadable file means `None`: the original's `catch` ignores the read error, and a process
/// that cannot read its own environment has nothing to restore.
#[must_use]
pub fn restore_sandbox_env(
    is_bun: bool,
    current: &BTreeMap<String, String>,
) -> Option<BTreeMap<String, String>> {
    if !is_bun || !current.is_empty() {
        return None;
    }
    let environ = std::fs::read(PROC_SELF_ENVIRON).ok()?;
    Some(parse_sandbox_environ(&environ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_equals_sign_splits_an_entry() {
        let parsed = parse_sandbox_environ(b"FOO=a=b\0");
        assert_eq!(parsed.get("FOO").map(String::as_str), Some("a=b"));
    }

    #[test]
    fn an_empty_value_is_kept() {
        let parsed = parse_sandbox_environ(b"EMPTY=\0");
        assert_eq!(parsed.get("EMPTY").map(String::as_str), Some(""));
    }

    #[test]
    fn an_entry_without_a_name_or_equals_sign_is_dropped() {
        let parsed = parse_sandbox_environ(b"=lead\0NOEQ\0");
        assert!(parsed.is_empty());
    }

    #[test]
    fn a_duplicate_name_takes_its_last_value() {
        let parsed = parse_sandbox_environ(b"A=1\0A=2\0");
        assert_eq!(parsed.get("A").map(String::as_str), Some("2"));
    }

    #[test]
    fn the_guards_are_the_bun_runtime_and_an_empty_environment() {
        let environ = b"A=1\0";
        let empty = BTreeMap::new();
        assert!(restored_sandbox_env(false, &empty, environ).is_none());
        let mut set = BTreeMap::new();
        set.insert("KEPT".to_owned(), "yes".to_owned());
        assert!(restored_sandbox_env(true, &set, environ).is_none());
        assert_eq!(
            restored_sandbox_env(true, &empty, environ)
                .expect("a Bun process with an empty environment is the case this exists for")
                .len(),
            1
        );
    }
}
