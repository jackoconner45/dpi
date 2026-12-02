// `/login` and `/logout`: provider authentication, `showOAuthSelector`.
//
// The flows are the host's, because each one is a sequence of dialogs; the messages are this command's.
// `/logout`'s two success messages differ because a stored API key and an OAuth session are different
// things to remove, and the API-key one says what it did *not* touch.

use super::context::{Dispatch, HostAction, Selector};

/// The status shown for `/logout` when no credential was stored by `/login`.
pub const NO_STORED_CREDENTIALS: &str = "No stored credentials to remove. /logout only removes credentials saved by /login; environment variables and models.json config are unchanged.";

/// The status shown after an OAuth session was removed.
#[must_use]
pub fn logged_out(provider_name: &str) -> String {
    format!("Logged out of {provider_name}")
}

/// The status shown after a stored API key was removed.
#[must_use]
pub fn api_key_removed(provider_name: &str) -> String {
    format!(
        "Removed stored API key for {provider_name}. Environment variables and models.json config are unchanged."
    )
}

/// The error shown when removing a credential failed.
#[must_use]
pub fn logout_failed(message: &str) -> String {
    format!("Logout failed: {message}")
}

/// Runs `/login [provider]`.
#[must_use]
pub fn handle(provider: Option<&str>) -> Dispatch {
    Dispatch::Host(HostAction::Open(Selector::Login {
        provider: provider.map(str::to_owned),
    }))
}

/// Runs `/logout`.
#[must_use]
pub fn handle_logout() -> Dispatch {
    Dispatch::Host(HostAction::Open(Selector::Logout))
}
