// `/settings`: open the settings menu, `showSettingsSelector`'s entry.

use super::context::{Dispatch, HostAction, Selector};

/// Runs `/settings`.
#[must_use]
pub fn handle() -> Dispatch {
    Dispatch::Host(HostAction::Open(Selector::Settings))
}
