// `/scoped-models`: open the menu that enables and disables models for Ctrl+P cycling.

use super::context::{Dispatch, HostAction, Selector};

/// Runs `/scoped-models`.
#[must_use]
pub fn handle() -> Dispatch {
    Dispatch::Host(HostAction::Open(Selector::ScopedModels))
}
