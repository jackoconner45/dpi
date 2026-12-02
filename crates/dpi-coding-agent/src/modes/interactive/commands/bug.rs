// `/bug`: report a bug to the developers, `handleBugCommand`.
//
// The report is assembled from the transcript, the diagnostics and an optional description; the flow
// lives in `modes/interactive/bug_report.rs`
// ([`crate::modes::interactive::bug_report::run_bug_report`]) and mounts its dialogs over the editor, so
// it runs on the thread that owns the components. This handler only forwards the description the user
// typed after `/bug`.

use super::context::{Dispatch, HostAction};

/// Runs `/bug [hint]`.
#[must_use]
pub fn handle(hint: Option<&str>) -> Dispatch {
    Dispatch::Host(HostAction::Bug {
        hint: hint.map(str::to_owned),
    })
}
