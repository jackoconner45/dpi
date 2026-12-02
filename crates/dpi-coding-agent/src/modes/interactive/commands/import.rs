// `/import`: replace the session with a JSONL file, `handleImportCommand`.
//
// The confirmation is the host's, because it is a dialog; the two messages before it and after it are
// this command's, and they are what a user reads either way.

use super::context::{CommandSink, Dispatch, HostAction};

/// The error shown for `/import` with no path.
pub const USAGE: &str = "Usage: /import <path.jsonl>";

/// The dialog's title.
pub const CONFIRM_TITLE: &str = "Import session";

/// The status shown when the user declines, or an extension vetoes the switch.
pub const CANCELLED: &str = "Import cancelled";

/// The confirmation's message, `Replace current session with {path}?`.
#[must_use]
pub fn confirm_message(path: &str) -> String {
    format!("Replace current session with {path}?")
}

/// The status shown after a successful import.
#[must_use]
pub fn imported(path: &str) -> String {
    format!("Session imported from: {path}")
}

/// The error shown when the file does not exist or cannot be read.
#[must_use]
pub fn failed(message: &str) -> String {
    format!("Failed to import session: {message}")
}

/// Runs `/import [path]`.
pub fn handle(path: Option<&str>, sink: &dyn CommandSink) -> Dispatch {
    let Some(path) = path else {
        sink.error(USAGE);
        return Dispatch::Done;
    };
    Dispatch::Host(HostAction::Import {
        path: path.to_owned(),
    })
}
