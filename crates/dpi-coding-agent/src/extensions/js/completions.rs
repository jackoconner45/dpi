// Argument completions for extension commands, looked up by the caller's synchronous path.
//
// `dpi.registerCommand("x", { getArgumentCompletions })` is part of the extension API, and the
// original hands that function straight to the palette: `interactive-mode.ts` copies
// `cmd.getArgumentCompletions` onto the `SlashCommand` row it builds. The TUI asks the row for
// completions while the user types, synchronously, so the port cannot answer with an async runner
// call - the completion path runs on the render thread and has no runtime to await on.
//
// The table below is the bridge: when an extension loads, it registers one closure per command that
// has a completer. The closure owns a clone of the extension's request sender, so calling it posts
// `Request::ArgumentCompletions` to the extension's own thread and waits for the answer, the same way
// `render_ui`/`input_ui` cross the boundary. Nothing here touches the runner lock, which is what keeps
// a synchronous call from deadlocking against a dispatch that is already in flight.
//
// Keyed by `(owner, command name)`: two extensions may register the same command name (the runner
// suffixes the invocation name), and each row must ask its own extension.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use dpi_tui::autocomplete::AutocompleteItem;

/// One command's completer.
pub type CompletionFn = std::sync::Arc<dyn Fn(&str) -> Option<Vec<AutocompleteItem>> + Send + Sync>;

fn table() -> &'static Mutex<HashMap<(String, String), CompletionFn>> {
    static TABLE: OnceLock<Mutex<HashMap<(String, String), CompletionFn>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Records `owner`'s completer for `command`.
pub fn insert(owner: &str, command: &str, completions: CompletionFn) {
    table()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((owner.to_owned(), command.to_owned()), completions);
}

/// The completer `owner` registered for `command`, if it has one.
#[must_use]
pub fn get(owner: &str, command: &str) -> Option<CompletionFn> {
    table()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(owner.to_owned(), command.to_owned()))
        .cloned()
}

/// Drops every completer `owner` registered, when its thread stops.
pub fn remove_owner(owner: &str) {
    table()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|(path, _), _| path != owner);
}
