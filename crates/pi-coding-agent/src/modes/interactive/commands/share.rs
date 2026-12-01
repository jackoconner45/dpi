// `/share`: share the session through Radius or a private gist, `handleShareCommand`.
//
// The flow itself lives in `modes/interactive/session_share.rs` ([`crate::modes::interactive::session_share::share_session`]);
// it mounts a loader over the editor, so it runs on the thread that owns the components. This handler only
// decides that the submission means "share" and hands it to the host.

use super::context::{Dispatch, HostAction};

/// Runs `/share`.
#[must_use]
pub fn handle() -> Dispatch {
    Dispatch::Host(HostAction::Share)
}
