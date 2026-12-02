// `/resume`: switch to another stored session, `showSessionSelector`'s entry.
//
// The selector lists the sessions; the switch is the runtime's. The two lines this module owns are the
// status after a successful switch and the one a cancelled resume leaves behind.

use super::context::{Dispatch, HostAction, Selector};

/// The status shown after a session was resumed.
pub const RESUMED: &str = "Resumed session";

/// The status shown when the user declined the resume.
pub const CANCELLED: &str = "Resume cancelled";

/// `quoteIfNeeded`: shell text that needs no quoting stays as it is, anything else is single-quoted.
///
/// The allowed set is the original's: non-empty and only `a-zA-Z0-9_\-./~:@`. A single quote inside a
/// quoted value is spelled `'\''`, which closes the quote, emits an escaped quote and reopens it.
#[must_use]
pub fn quote_if_needed(value: &str) -> String {
    if !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '_' | '-' | '.' | '/' | '~' | ':' | '@')
        })
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// `formatResumeCommand`: the command that brings this session back, or `None` when there is none.
///
/// `None` when stdout is not a terminal (the command would be piped, not run by the user), when the
/// session was never persisted, or when its file no longer exists. The arguments are `dpi`, then
/// `--session-dir <dir>` when the directory is not the default one, then `--session <id>`.
#[must_use]
pub fn format_resume_command(
    persisted: bool,
    session_file: Option<&str>,
    session_dir: &str,
    uses_default_session_dir: bool,
    session_id: &str,
    stdout_is_tty: bool,
) -> Option<String> {
    if !stdout_is_tty || !persisted {
        return None;
    }
    session_file.filter(|path| std::path::Path::new(path).exists())?;
    let mut args = vec![crate::config::DEFAULT_APP_NAME.to_owned()];
    if !uses_default_session_dir {
        args.push("--session-dir".to_owned());
        args.push(session_dir.to_owned());
    }
    args.push("--session".to_owned());
    args.push(session_id.to_owned());
    Some(
        args.iter()
            .map(|arg| quote_if_needed(arg))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Runs `/resume`.
#[must_use]
pub fn handle() -> Dispatch {
    Dispatch::Host(HostAction::Open(Selector::Session))
}
