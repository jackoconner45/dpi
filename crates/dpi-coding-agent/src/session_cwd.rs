// A session whose stored working directory no longer exists, and what to ask about it.
//
// `core/session-cwd.ts`. A session file records the directory it ran in, and a resumable session may
// be started on another machine, after a rename, or from a checkout that was moved. The session still
// opens: the caller asks whether to continue in the current directory once, or fork into it, and
// [`assert_session_cwd_exists`] is what a non-interactive caller uses instead.
//
// ## The session is a trait
//
// The original takes an object with `getCwd()` and `getSessionFile()`. Session management is not
// ported, so the port takes a two-method trait rather than a concrete manager: any caller that can
// name a directory and a session file can ask the question, and a test needs no session on disk.
//
// ## Existence is a filesystem question
//
// `existsSync` is `Path::exists`, and the working directory comes from the session, never from the
// process: `get_missing_session_cwd_issue` takes the fallback directory as an argument, which is the
// directory the caller would run in.

use std::path::Path;

/// What a session knows about where it ran.
pub trait SessionCwdSource {
    /// The directory the session recorded, which may no longer exist.
    fn cwd(&self) -> &str;

    /// The session file, when the session was saved rather than started fresh.
    fn session_file(&self) -> Option<&str>;
}

/// A saved session whose working directory is gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCwdIssue {
    /// The session file, when the session has one.
    pub session_file: Option<String>,
    /// The stored directory that does not exist.
    pub session_cwd: String,
    /// The directory the caller would run in instead.
    pub fallback_cwd: String,
}

/// How to open a session whose stored cwd is missing: run it in the current cwd once, or fork it there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissingSessionCwdChoice {
    /// Continue in the current directory; the session is asked again next time.
    Continue,
    /// Fork into the current directory: a new session id, the original kept.
    Fork,
}

/// One answer a prompt offers; `choice` is `None` for cancelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingSessionCwdOption {
    /// What the prompt shows.
    pub label: String,
    /// The action, or `None` to cancel.
    pub choice: Option<MissingSessionCwdChoice>,
}

/// The issue, when the session's stored directory is set and missing.
///
/// A fresh session, a session without a recorded directory, and a directory that still exists all
/// answer `None`: there is nothing to ask about.
#[must_use]
pub fn get_missing_session_cwd_issue(
    session: &dyn SessionCwdSource,
    fallback_cwd: &str,
) -> Option<SessionCwdIssue> {
    let session_file = session.session_file()?;
    let session_cwd = session.cwd();
    if session_cwd.is_empty() || Path::new(session_cwd).exists() {
        return None;
    }
    Some(SessionCwdIssue {
        session_file: Some(session_file.to_string()),
        session_cwd: session_cwd.to_string(),
        fallback_cwd: fallback_cwd.to_string(),
    })
}

/// The message of a session that cannot be opened where it was saved.
#[must_use]
pub fn format_missing_session_cwd_error(issue: &SessionCwdIssue) -> String {
    let session_file = match &issue.session_file {
        Some(path) => format!("\nSession file: {path}"),
        None => String::new(),
    };
    format!(
        "Stored session working directory does not exist: {}{session_file}\nCurrent working directory: {}",
        issue.session_cwd, issue.fallback_cwd
    )
}

/// The one-line question a prompt shows above its answers.
#[must_use]
pub fn format_missing_session_cwd_prompt(issue: &SessionCwdIssue) -> String {
    format!("Session cwd does not exist: {}", issue.session_cwd)
}

/// The prompt's answers, naming the current directory; the last one cancels.
#[must_use]
pub fn get_missing_session_cwd_options(issue: &SessionCwdIssue) -> Vec<MissingSessionCwdOption> {
    vec![
        MissingSessionCwdOption {
            label: format!("Continue in {} (asks again next time)", issue.fallback_cwd),
            choice: Some(MissingSessionCwdChoice::Continue),
        },
        MissingSessionCwdOption {
            label: format!(
                "Fork into {} (new session ID, original kept)",
                issue.fallback_cwd
            ),
            choice: Some(MissingSessionCwdChoice::Fork),
        },
        MissingSessionCwdOption {
            label: "Cancel".to_string(),
            choice: None,
        },
    ]
}

/// A session whose stored working directory is gone, as an error a caller can propagate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingSessionCwdError {
    /// What is missing, and where the caller would run instead.
    pub issue: SessionCwdIssue,
}

impl std::fmt::Display for MissingSessionCwdError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&format_missing_session_cwd_error(&self.issue))
    }
}

impl std::error::Error for MissingSessionCwdError {}

/// Refuses a session whose stored working directory is gone.
///
/// # Errors
///
/// Returns [`MissingSessionCwdError`] carrying the issue when there is one.
pub fn assert_session_cwd_exists(
    session: &dyn SessionCwdSource,
    fallback_cwd: &str,
) -> Result<(), MissingSessionCwdError> {
    match get_missing_session_cwd_issue(session, fallback_cwd) {
        Some(issue) => Err(MissingSessionCwdError { issue }),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session that answers the two questions the issue depends on.
    struct Session {
        cwd: String,
        file: Option<String>,
    }

    impl SessionCwdSource for Session {
        fn cwd(&self) -> &str {
            &self.cwd
        }

        fn session_file(&self) -> Option<&str> {
            self.file.as_deref()
        }
    }

    fn session(cwd: &str, file: Option<&str>) -> Session {
        Session {
            cwd: cwd.to_string(),
            file: file.map(str::to_string),
        }
    }

    #[test]
    fn a_missing_directory_is_an_issue_with_the_session_file() {
        let issue = get_missing_session_cwd_issue(
            &session("/nonexistent/dpi-cwd", Some("/sessions/a.jsonl")),
            "/current",
        )
        .expect("an issue");
        assert_eq!(issue.session_cwd, "/nonexistent/dpi-cwd");
        assert_eq!(issue.session_file.as_deref(), Some("/sessions/a.jsonl"));
        assert_eq!(
            format_missing_session_cwd_error(&issue),
            "Stored session working directory does not exist: /nonexistent/dpi-cwd\n\
             Session file: /sessions/a.jsonl\n\
             Current working directory: /current"
        );
        assert_eq!(
            format_missing_session_cwd_prompt(&issue),
            "Session cwd does not exist: /nonexistent/dpi-cwd"
        );
    }

    #[test]
    fn a_fresh_session_or_a_present_directory_is_no_issue() {
        assert!(
            get_missing_session_cwd_issue(&session("/nonexistent/dpi-cwd", None), "/current")
                .is_none()
        );
        assert!(
            get_missing_session_cwd_issue(&session("/", Some("/sessions/a.jsonl")), "/current")
                .is_none()
        );
        assert!(
            get_missing_session_cwd_issue(&session("", Some("/sessions/a.jsonl")), "/current")
                .is_none()
        );
    }

    #[test]
    fn the_error_omits_a_missing_session_file() {
        let issue = SessionCwdIssue {
            session_file: None,
            session_cwd: "/gone".to_string(),
            fallback_cwd: "/current".to_string(),
        };
        assert_eq!(
            format_missing_session_cwd_error(&issue),
            "Stored session working directory does not exist: /gone\n\
             Current working directory: /current"
        );
    }

    #[test]
    fn the_options_name_the_fallback_and_end_with_cancel() {
        let issue = SessionCwdIssue {
            session_file: Some("/sessions/a.jsonl".to_string()),
            session_cwd: "/gone".to_string(),
            fallback_cwd: "/current".to_string(),
        };
        let options = get_missing_session_cwd_options(&issue);
        assert_eq!(
            options
                .iter()
                .map(|option| option.label.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Continue in /current (asks again next time)",
                "Fork into /current (new session ID, original kept)",
                "Cancel",
            ]
        );
        assert_eq!(options[0].choice, Some(MissingSessionCwdChoice::Continue));
        assert_eq!(options[1].choice, Some(MissingSessionCwdChoice::Fork));
        assert_eq!(options[2].choice, None);
    }

    #[test]
    fn asserting_reports_the_issue_as_an_error() {
        let error = assert_session_cwd_exists(
            &session("/nonexistent/dpi-cwd", Some("/sessions/a.jsonl")),
            "/current",
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Stored session working directory does not exist: /nonexistent/dpi-cwd\n\
             Session file: /sessions/a.jsonl\n\
             Current working directory: /current"
        );
        assert!(
            assert_session_cwd_exists(&session("/", Some("/sessions/a.jsonl")), "/current").is_ok()
        );
    }
}
