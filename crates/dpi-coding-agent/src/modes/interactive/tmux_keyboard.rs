// The tmux keyboard probe: the warning the interactive mode shows when the running tmux is not
// forwarding the keys dpi needs.
//
// `checkTmuxKeyboardSetup` in `interactive-mode.ts` asks tmux for two options and turns the answers
// into at most one warning, which `showWarning` puts in the transcript. The probe is a process call
// with a deadline in the original too (`setTimeout(..., 2000)` per query), so it lives here rather
// than in the renderer: the decision is a matrix of two answers and a test drives it without tmux.
//
// The original's rules, kept verbatim:
//
//   * no `TMUX` in the environment (or an empty one) means the probe never runs;
//   * a query that cannot be made - no `tmux`, a non-zero exit, or the 2 s timeout - answers
//     `undefined`, and `undefined` for `extended-keys` means no warning at all;
//   * `extended-keys` that is neither `on` nor `always` is the first warning;
//   * otherwise `extended-keys-format` of `xterm` is the second.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// `extended-keys` values that need no warning.
const EXTENDED_KEYS_ON: [&str; 2] = ["on", "always"];

/// The warning the two answers call for, or `None`.
///
/// `extended_keys` is `None` when the query could not be made, which the original treats as "do not
/// warn": a terminal that answers nothing is not evidence that the option is off.
#[must_use]
pub fn warning(extended_keys: Option<&str>, extended_keys_format: Option<&str>) -> Option<String> {
    let extended_keys = extended_keys?;
    if !EXTENDED_KEYS_ON.contains(&extended_keys) {
        return Some(
            "tmux extended-keys is off. Modified Enter keys may not work. Add `set -g extended-keys \
             on` to ~/.tmux.conf and restart tmux."
                .to_owned(),
        );
    }
    if extended_keys_format == Some("xterm") {
        return Some(
            "tmux extended-keys-format is xterm. dpi works best with csi-u. Add `set -g \
             extended-keys-format csi-u` to ~/.tmux.conf and restart tmux."
                .to_owned(),
        );
    }
    None
}

/// Runs the probe against this process's environment and the `tmux` on `PATH`.
///
/// Both queries are started before either is waited on, as the original's `Promise.all` does, and
/// one deadline covers the pair: a tmux that hangs costs the startup 2 s once, not twice.
#[must_use]
pub fn probe() -> Option<String> {
    match std::env::var("TMUX") {
        Ok(value) if !value.is_empty() => {}
        _ => return None,
    }
    let extended_keys = start("extended-keys");
    let extended_keys_format = start("extended-keys-format");
    let deadline = Instant::now() + Duration::from_secs(2);
    let extended_keys = finish(extended_keys, deadline);
    let extended_keys_format = finish(extended_keys_format, deadline);
    warning(extended_keys.as_deref(), extended_keys_format.as_deref())
}

/// Starts one `tmux show -gv <option>` query, or `None` when tmux cannot be started.
fn start(option: &str) -> Option<Child> {
    Command::new("tmux")
        .args(["show", "-gv", option])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// Waits for one query's trimmed answer, killing it at `deadline`.
fn finish(child: Option<Child>, deadline: Instant) -> Option<String> {
    let mut child = child?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut output = String::new();
                child.stdout.take()?.read_to_string(&mut output).ok()?;
                return Some(output.trim().to_owned());
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two strings `interactive-mode.ts` builds, before `showWarning` prefixes `Warning: `.
    const OFF: &str = "tmux extended-keys is off. Modified Enter keys may not work. Add `set -g \
                       extended-keys on` to ~/.tmux.conf and restart tmux.";
    const XTERM: &str = "tmux extended-keys-format is xterm. dpi works best with csi-u. Add `set -g \
                         extended-keys-format csi-u` to ~/.tmux.conf and restart tmux.";

    #[test]
    fn a_query_that_cannot_be_made_does_not_warn() {
        assert_eq!(warning(None, None), None);
        assert_eq!(warning(None, Some("xterm")), None);
    }

    #[test]
    fn extended_keys_off_or_missing_is_the_first_warning() {
        for value in ["off", ""] {
            assert_eq!(warning(Some(value), Some("csi-u")), Some(OFF.to_owned()));
        }
    }

    #[test]
    fn on_and_always_are_silent_except_for_an_xterm_format() {
        for value in ["on", "always"] {
            assert_eq!(warning(Some(value), Some("csi-u")), None);
            assert_eq!(warning(Some(value), None), None);
            assert_eq!(warning(Some(value), Some("xterm")), Some(XTERM.to_owned()));
        }
    }
}
