// Turning settings-file failures into user-facing diagnostics: `core/settings-diagnostics.ts`.
//
// Two small functions, and the second is the reason this is a module rather than three lines at each
// call site: startup builds one settings manager and the running session builds another, and both can
// report the *same* malformed file. Without de-duplication a single bad `settings.json` would appear
// twice in the startup banner, which a user reads as two separate problems.
//
// The original de-duplicates on the string `${type}\0${message}`. That is a text key built by
// interpolation, and this workspace's rule is to compare field by field instead - the type and the
// message are both `Copy`-comparable, so the seen-set holds a borrowed pair and nothing is allocated per
// diagnostic.

use std::collections::HashSet;

use crate::core::agent_session_services::{AgentSessionRuntimeDiagnostic, DiagnosticLevel};
use crate::settings_manager::SettingsManager;

/// The diagnostics a settings manager's load errors amount to, `collectSettingsDiagnostics`.
///
/// Drains, so each error is reported once: the original's `drainErrors()` empties the manager's list for
/// the same reason.
pub fn collect_settings_diagnostics(
    settings_manager: &mut SettingsManager,
) -> Vec<AgentSessionRuntimeDiagnostic> {
    settings_manager
        .drain_errors()
        .into_iter()
        .map(|error| AgentSessionRuntimeDiagnostic {
            level: DiagnosticLevel::Warning,
            // A path, when the storage knew it, is the more useful of the two messages: it names the
            // file a user has to edit. Without one the scope is all there is to say.
            // The original tests `path ?` rather than `path !== undefined`, so an EMPTY path takes the
            // scope branch. That is not pedantry: `""` is a path the storage can know and still not
            // name, and reporting `Invalid settings file : bad` would be worse than naming the scope.
            message: match error.path.as_deref() {
                Some(path) if !path.is_empty() => {
                    format!("Invalid settings file {path}: {}", error.error)
                }
                _ => format!("Invalid {} settings: {}", error.scope.as_str(), error.error),
            },
        })
        .collect()
}

/// Removes duplicate type/message pairs, keeping the first, `deduplicateDiagnostics`.
///
/// The original builds a text key per diagnostic. This keeps a set of borrowed `(level, message)`
/// pairs instead, so the comparison allocates nothing and the message is never re-serialized.
#[must_use]
pub fn deduplicate_diagnostics(
    diagnostics: &[AgentSessionRuntimeDiagnostic],
) -> Vec<AgentSessionRuntimeDiagnostic> {
    let mut seen: HashSet<(DiagnosticLevel, &str)> = HashSet::new();
    diagnostics
        .iter()
        .filter(|diagnostic| seen.insert((diagnostic.level, diagnostic.message.as_str())))
        .cloned()
        .collect()
}
