// The error shapes an execution reports, and the script-error stack text a model reads.
//
// `kind` is the four-way classification the original promises: a script failure, the deadline, the
// caller's abort, or the sandbox itself. `name` and `stack` are the script's own error fields for
// `script` errors and are absent otherwise.
//
// The stack text matters more than its shape: a model reads it. QuickJS builds frames only
// (`    at f (codemode.js:2:31)`), so the prelude prefixes `Name: message` the way V8 does and drops
// its own frames. This module holds the Rust half of that agreement: the same prefixing and the same
// frame filtering, for errors that surface outside the prelude (a compile error, a failed job).

use std::fmt;

use serde::Serialize;

/// Why an execution ended without a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorKind {
    /// The script threw, failed to parse, or could not be described.
    Script,
    /// The deadline expired, or the interrupt budget ran out.
    Timeout,
    /// The caller's signal fired, or the sandbox was closed.
    Aborted,
    /// The VM or its host side failed outside the script's control.
    Sandbox,
}

/// A failed execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExecutionError {
    /// Which of the four failures this is.
    pub kind: ErrorKind,
    /// The script's error name, for `script` errors that carry one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The message the model reads.
    pub message: String,
    /// `Name: message` followed by QuickJS frames, for `script` errors.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
}

impl ExecutionError {
    /// A failure with a plain message and no script fields.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            name: None,
            message: message.into(),
            stack: None,
        }
    }

    /// The deadline expired after `timeout_ms`.
    pub fn timeout(timeout_ms: u64) -> Self {
        Self::new(
            ErrorKind::Timeout,
            format!("Execution timed out after {timeout_ms} ms"),
        )
    }

    /// The caller's signal fired, with the signal's reason.
    pub fn aborted(reason: impl Into<String>) -> Self {
        Self::new(ErrorKind::Aborted, reason)
    }

    /// The interrupt budget ran out, which the caller launcher reports as a timeout.
    pub fn budget_exhausted(budget: u64) -> Self {
        Self::new(
            ErrorKind::Timeout,
            format!("Execution exceeded its interrupt budget of {budget}"),
        )
    }

    /// A broken bridge: a payload from the VM that does not decode.
    ///
    /// The original blames a script that patched a built-in (`Array.prototype.toJSON`) for such a
    /// payload, because the prelude serializes inside the same realm.
    pub fn bridge(reason: &str) -> Self {
        Self::new(
            ErrorKind::Sandbox,
            format!(
                "Sandbox bridge broken: {reason}. The script may have modified built-ins such as a prototype's toJSON."
            ),
        )
    }

    /// A `script` error described by its name, message and stack frames.
    pub fn script(name: Option<String>, message: impl Into<String>, stack: Option<String>) -> Self {
        Self {
            kind: ErrorKind::Script,
            name,
            message: message.into(),
            stack,
        }
    }
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ExecutionError {}

/// `Name: message`, or just the name when the message is empty.
///
/// Both halves are coerced: a script can set `error.name` to a number, and the original reports
/// `String(error.name)`.
pub fn error_head(name: &str, message: &str) -> String {
    if message.is_empty() {
        name.to_string()
    } else {
        format!("{name}: {message}")
    }
}

/// `head` followed by the stack's frames, dropping blanks and the prelude's own frames.
///
/// QuickJS's `stack` holds frames only, so this is what turns one into the V8-shaped text a model
/// reads. The prelude filter matters: a rejected tool call's rethrow passes through `settle`.
pub fn format_stack(head: &str, stack: &str) -> String {
    let mut text = std::string::String::from(head);
    for line in stack.split('\n') {
        if line.trim().is_empty() || line.contains("codemode-prelude.js") {
            continue;
        }
        text.push('\n');
        text.push_str(line);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_head_omits_an_empty_message() {
        assert_eq!(error_head("Error", "boom"), "Error: boom");
        assert_eq!(error_head("Error", ""), "Error");
    }

    #[test]
    fn frames_keep_their_leading_space_and_prelude_frames_are_dropped() {
        let stack = "    at f (codemode.js:1:2)\n    at run (codemode-prelude.js:442:30)\n\n    at g (codemode.js:2:3)";
        assert_eq!(
            format_stack("Error: x", stack),
            "Error: x\n    at f (codemode.js:1:2)\n    at g (codemode.js:2:3)"
        );
    }
}
