// `/arminsayshi` and `/dementedelves`: the two easter eggs, `handleArminSaysHi` and `handleDementedDelves`.
//
// Both are components the host draws; nothing about them is text, so all this module owns is telling the
// dispatcher which one to ask for.

use super::context::{Dispatch, EasterEgg, HostAction};

/// Runs `/arminsayshi`.
#[must_use]
pub fn armin() -> Dispatch {
    Dispatch::Host(HostAction::EasterEgg(EasterEgg::Armin))
}

/// Runs `/dementedelves`.
#[must_use]
pub fn demented_elves() -> Dispatch {
    Dispatch::Host(HostAction::EasterEgg(EasterEgg::DementedElves))
}
