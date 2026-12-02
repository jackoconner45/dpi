// The Program Status Protocol (OSC 7501), ported from packages/tui/src/program-status.ts.
//
// A program tells the terminal whether it is idle, working, blocked on the user, done, or failed.
// Only the root record is supported. Spec:
// https://www.superlogical.com/rex/docs/build/program-status
//
// The body is `key=value` pairs joined by `:`; a terminal discards a report whose text contains a
// control character, so the message is sanitized first and base64-encoded to survive the rest.

use crate::base64::base64_encode;
use crate::js_string::trim;
use crate::transform::replace_control_characters;

/// What a program reports about itself.
///
/// The original is one interface with an optional `kind` that only applies to the `blocked` state;
/// here the kind is a field of the variant that can carry it, so an idle status cannot have one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramStatus {
    /// What the program is doing, plus the fields that state allows.
    pub state: ProgramState,
    /// Stable program name, `[A-Za-z0-9_.+-]{1,32}`. Other values are omitted from the report.
    pub app: Option<String>,
    /// One human-readable line. Control characters become spaces; longer text is cut to the limit.
    pub message: Option<String>,
}

impl ProgramStatus {
    /// What `set_program_status` keeps for re-reporting: everything except `clear`, which removes
    /// the remembered status rather than becoming one.
    pub fn remembered(&self) -> Option<ProgramStatus> {
        if self.state == ProgramState::Clear {
            None
        } else {
            Some(self.clone())
        }
    }
}

/// The program's state, with the detail each state carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramState {
    /// Nothing running.
    Idle,
    /// Working; a spinner is acceptable.
    Working,
    /// Blocked on the user, waiting for what `kind` names.
    ///
    /// The original's `kind` is optional and only sent for `blocked`, so a blocked status may carry
    /// no kind at all and then reports none. `Option` keeps that accept boundary rather than
    /// requiring a kind the protocol allows to be absent.
    Blocked(Option<BlockedKind>),
    /// Finished successfully.
    Done,
    /// Failed.
    Error,
    /// Remove the previously reported status instead of reporting one.
    Clear,
}

impl ProgramState {
    /// The state name used on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            ProgramState::Idle => "idle",
            ProgramState::Working => "working",
            ProgramState::Blocked(_) => "blocked",
            ProgramState::Done => "done",
            ProgramState::Error => "error",
            ProgramState::Clear => "clear",
        }
    }
}

/// What a blocked program waits for. The original only sends it for `blocked`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockedKind {
    /// Permission prompt.
    Permission,
    /// Question prompt.
    Question,
    /// Authentication prompt.
    Auth,
}

impl BlockedKind {
    /// The kind name used on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            BlockedKind::Permission => "permission",
            BlockedKind::Question => "question",
            BlockedKind::Auth => "auth",
        }
    }
}

/// Feature detection query. A supporting terminal replies with the same body.
pub const PROGRAM_STATUS_QUERY: &str = "\x1b]7501;?\x1b\\";

/// Whether `sequence` is the reply to [`PROGRAM_STATUS_QUERY`].
///
/// Later spec revisions may add pairs after the `?`, so the payload is not compared with `?` alone.
pub fn is_program_status_reply(sequence: &str) -> bool {
    let Some(payload) = sequence.strip_prefix("\x1b]7501;?") else {
        return false;
    };
    // The payload may not contain BEL or ESC: either would terminate it early.
    let Some(terminator_at) = payload.find(['\u{0007}', '\u{001b}']) else {
        return false;
    };
    let terminator = &payload[terminator_at..];
    (terminator == "\u{0007}" || terminator == "\u{001b}\\")
        && payload[..terminator_at].chars().all(|ch| ch != '\u{001b}')
}

/// Whether `app` is `[A-Za-z0-9_.+-]{1,32}`.
fn is_reportable_app(app: &str) -> bool {
    (1..=32).contains(&app.chars().count())
        && app
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '+' | '-'))
}

/// Decoded `msg` limit. Its base64 encoding stays under the 2732-byte encoded limit.
const MAX_MESSAGE_BYTES: usize = 2048;

/// Cut `text` to at most `max_bytes` UTF-8 bytes without splitting a character.
fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut bytes = 0;
    let mut end = 0;
    for ch in text.chars() {
        let size = ch.len_utf8();
        if bytes + size > max_bytes {
            break;
        }
        bytes += size;
        end += size;
    }
    &text[..end]
}

/// Encode a status report.
///
/// Terminals discard reports whose text contains control characters, so they are replaced with
/// spaces; the trimming happens afterwards, exactly as the original orders it.
pub fn format_program_status(status: &ProgramStatus) -> String {
    let mut pairs = vec![format!("state={}", status.state.as_str())];
    if let Some(app) = status.app.as_deref() {
        if is_reportable_app(app) {
            pairs.push(format!("app={app}"));
        }
    }
    if let ProgramState::Blocked(Some(kind)) = status.state {
        pairs.push(format!("kind={}", kind.as_str()));
    }
    let sanitized = replace_control_characters(status.message.as_deref().unwrap_or(""));
    let message = truncate_utf8(trim(&sanitized), MAX_MESSAGE_BYTES);
    if !message.is_empty() {
        pairs.push(format!("msg={}", base64_encode(message.as_bytes())));
    }
    format!("\x1b]7501;{}\x1b\\", pairs.join(":"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names_outside_the_pattern_are_omitted() {
        let status = ProgramStatus {
            state: ProgramState::Working,
            app: Some("not an app".to_string()),
            message: None,
        };
        assert_eq!(
            format_program_status(&status),
            "\x1b]7501;state=working\x1b\\"
        );
    }

    #[test]
    fn control_characters_become_spaces() {
        let status = ProgramStatus {
            state: ProgramState::Working,
            app: None,
            message: Some("a\n\tb".to_string()),
        };
        assert_eq!(
            format_program_status(&status),
            "\x1b]7501;state=working:msg=YSBi\x1b\\"
        );
    }

    #[test]
    fn reply_accepts_later_spec_pairs() {
        assert!(is_program_status_reply("\x1b]7501;?\x1b\\"));
        assert!(is_program_status_reply("\x1b]7501;?x=1\x07"));
        assert!(!is_program_status_reply("\x1b]7501;\x1b\\"));
        assert!(!is_program_status_reply("\x1b]7501;?\x1b\\x"));
    }
}
