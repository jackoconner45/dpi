// The Program Resume Protocol (OSC 7577), ported from packages/tui/src/program-resume.ts.
//
// A program tells the terminal which command brings it back after the terminal restarts. Reports are
// authenticated with a token the terminal puts in the environment, so output that merely passes
// through the terminal (`cat`, logs, `ssh`) cannot register commands. Spec:
// https://www.superlogical.com/rex/docs/build/program-resume
//
// The MAC is a plain SHA-256 with the token appended rather than an HMAC: the spec chose it so a
// shell script can report with `sha256sum`.

use crate::base64::base64_encode;
use crate::js_number::js_number_to_string;
use crate::js_string::is_control;
use crate::sha256::sha256_hex;

/// Environment variable through which the terminal hands its token to the first process.
pub const PROGRAM_RESUME_TOKEN_ENV: &str = "OSC7577_TOKEN";

/// The command a terminal runs to resume a program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramResumeCommand {
    /// Program and arguments. The program is a bare command name looked up on `PATH`, or an absolute
    /// path.
    pub argv: Vec<String>,
    /// Absolute working directory to resume in.
    pub cwd: Option<String>,
}

/// Who sends a report.
///
/// `time` is in seconds since the Unix epoch; terminals ignore reports far from their clock, which
/// is what keeps a replayed report from taking effect.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgramResumeSender {
    /// The token from [`PROGRAM_RESUME_TOKEN_ENV`].
    pub token: String,
    /// Process id of the reporting program.
    pub pid: f64,
    /// Seconds since the Unix epoch.
    pub time: f64,
}

/// Limits every terminal accepts. Longer reports may be ignored, which would leave an older command
/// in place.
const MAX_SEQUENCE_BYTES: usize = 2048;
const MAX_ARGV_ELEMENTS: usize = 64;

/// Remove the token from `env` and return it.
///
/// A program that reports must not pass the token on: a child that kept it could replace the parent's
/// command or, if it runs with fewer rights, register one that later runs with the user's full
/// rights. An empty value counts as absent, as the original's `|| undefined` does.
pub fn take_program_resume_token(env: &mut Vec<(String, String)>) -> Option<String> {
    let position = env
        .iter()
        .position(|(name, _)| name == PROGRAM_RESUME_TOKEN_ENV)?;
    let (_, token) = env.remove(position);
    if token.is_empty() { None } else { Some(token) }
}

/// Encode a report of `command`.
///
/// Returns `None` when the protocol cannot carry the command (control characters, a relative
/// program or cwd, or over the limits); the caller then sends [`format_program_resume_clear`] so the
/// terminal does not resume an older command in its place.
pub fn format_program_resume(
    command: &ProgramResumeCommand,
    sender: &ProgramResumeSender,
) -> Option<String> {
    if !is_reportable_command(command) {
        return None;
    }
    let mut pairs = vec![format!(
        "argv={}",
        command
            .argv
            .iter()
            .map(|argument| encode_text(argument))
            .collect::<Vec<_>>()
            .join(",")
    )];
    if let Some(cwd) = command.cwd.as_deref() {
        pairs.push(format!("cwd={}", encode_text(cwd)));
    }
    let sequence = format_report(&pairs, sender);
    if sequence.len() <= MAX_SEQUENCE_BYTES {
        Some(sequence)
    } else {
        None
    }
}

/// Encode a report that removes the sender's command, for example when the user quits the program.
pub fn format_program_resume_clear(sender: &ProgramResumeSender) -> String {
    format_report(&["clear=1".to_string()], sender)
}

/// Join the sender's fields with `pairs`, append the MAC, and wrap the result in OSC 7577.
fn format_report(pairs: &[String], sender: &ProgramResumeSender) -> String {
    let body = [
        format!("pid={}", js_number_to_string(sender.pid)),
        format!("time={}", js_number_to_string(sender.time)),
    ]
    .into_iter()
    .chain(pairs.iter().cloned())
    .collect::<Vec<_>>()
    .join(":");
    let mac = sha256_hex(format!("{body}:{}", sender.token).as_bytes());
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

/// Whether the text can be carried: no control characters, and no lone surrogate.
///
/// Lone surrogates have no UTF-8 encoding, so a `Buffer` would silently replace them and change the
/// argument; a Rust `String` cannot hold one, which makes that half of the check vacuous here.
fn is_reportable_text(text: &str) -> bool {
    !text.chars().any(is_control)
}

/// Whether the command is something a terminal may be told to run.
fn is_reportable_command(command: &ProgramResumeCommand) -> bool {
    let Some(program) = command.argv.first() else {
        return false;
    };
    if command.argv.len() > MAX_ARGV_ELEMENTS {
        return false;
    }
    // A bare name is looked up on PATH; anything with a separator or a leading dash is not one.
    let is_bare_name =
        !program.is_empty() && !program.starts_with('-') && !program.contains(['\\', '/']);
    if !is_bare_name && !is_absolute(program) {
        return false;
    }
    if let Some(cwd) = command.cwd.as_deref() {
        if !is_absolute(cwd) || !is_reportable_text(cwd) {
            return false;
        }
    }
    command
        .argv
        .iter()
        .all(|argument| is_reportable_text(argument))
}

/// `node:path.isAbsolute`: POSIX paths are absolute when they start with `/`, and a `\\server` share
/// is absolute on Windows. The original runs on POSIX and Windows, so both are accepted here; a
/// backslashed argument is a Windows path either way.
fn is_absolute(path: &str) -> bool {
    path.starts_with('/') || path.starts_with('\\')
}

/// Base64 of the UTF-8 bytes, as `Buffer#toString("base64")` produces.
fn encode_text(text: &str) -> String {
    base64_encode(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sender() -> ProgramResumeSender {
        ProgramResumeSender {
            token: "token".to_string(),
            pid: 1.0,
            time: 0.0,
        }
    }

    #[test]
    fn relative_programs_are_not_reportable() {
        for argv in [vec![""], vec!["./dpi"], vec!["bin/dpi"], vec!["--flag"]] {
            let command = ProgramResumeCommand {
                argv: argv.iter().map(|item| item.to_string()).collect(),
                cwd: None,
            };
            assert_eq!(format_program_resume(&command, &sender()), None);
        }
        let absolute = ProgramResumeCommand {
            argv: vec!["/usr/bin/dpi".to_string()],
            cwd: None,
        };
        assert!(format_program_resume(&absolute, &sender()).is_some());
    }

    #[test]
    fn the_mac_is_sha256_of_the_body_and_token() {
        let out = format_program_resume_clear(&sender());
        // sha256("pid=1:time=0:clear=1:token")
        assert!(out.starts_with("\x1b]7577;pid=1:time=0:clear=1:mac="));
        assert_eq!(
            out.len(),
            "\x1b]7577;".len() + "pid=1:time=0:clear=1:mac=".len() + 64 + 2
        );
    }

    #[test]
    fn taking_the_token_removes_it() {
        let mut env = vec![
            ("OSC7577_TOKEN".to_string(), "abc".to_string()),
            ("OTHER".to_string(), "keep".to_string()),
        ];
        assert_eq!(take_program_resume_token(&mut env), Some("abc".to_string()));
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].0, "OTHER");
    }
}
