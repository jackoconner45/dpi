// `/new`: start a new session, `handleClearCommand`.
//
// The session replacement itself is the runtime's; what this command owns is the line the user sees
// afterwards, and the refusal when an extension cancels it (no line at all, as in the original).

use super::context::Dispatch;

/// The status shown after a new session was created.
pub const STARTED: &str = "✓ New session started";

/// The error shown when the runtime could not create one.
#[must_use]
pub fn failed(message: &str) -> String {
    format!("Failed to create session: {message}")
}

/// Runs `/new`.
#[must_use]
pub fn handle() -> Dispatch {
    Dispatch::Host(super::context::HostAction::New)
}
