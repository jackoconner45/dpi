// `/trust`: open the project-trust selector, `showTrustSelector`.
//
// The decision is saved by the selector's callback, because it is the selector's result: this command
// only mounts it. The message after a save names the app and says a restart is needed, because the
// current process read its trust at startup and cannot re-read it safely mid-session.

use super::context::Dispatch;

/// The status shown after a trust decision was stored.
#[must_use]
pub fn saved(trusted: bool, app_name: &str) -> String {
    format!(
        "Saved trust decision: {}. Restart {app_name} for this to take effect.",
        if trusted { "trusted" } else { "untrusted" }
    )
}

/// Runs `/trust`.
#[must_use]
pub fn handle() -> Dispatch {
    Dispatch::Host(super::context::HostAction::Open(
        super::context::Selector::Trust,
    ))
}
