// Exporting a session branch as JSONL: `core/session-export.ts`.
//
// Two functions, and the second is the first plus a file. What is worth getting right is the
// `parentId` rewrite: a live session's entries already carry their real parent links, but an export is
// a *fresh* file whose header is new, so the walk re-chains them from the header down. An export that
// copied the original parents would reference entries the exported file does not hold.
//
// The trailing-entries hook exists so a caller can append export-only records - a summary marker, an
// attribution note - that are not part of the session but belong in the file. They are appended after
// the branch and chained onto its last entry, which is why the hook is handed both the current parent
// id and the export's timestamp.
//
// ## The clock and the cwd are arguments
//
// The original reads `new Date().toISOString()` and `process.cwd()`. This crate's convention is that
// the clock and the working directory are the host's, so both are parameters: a test pins them and
// compares the exact file, which is what makes the header reproducible.

use std::path::Path;

use dpi_ai_core::JsonValue;

use crate::session_manager::{
    CURRENT_SESSION_VERSION, SessionHeader, SessionManager, iso_timestamp,
};
use crate::utils::paths::{PathInputOptions, resolve_path};

/// What an export-only record hook may append.
///
/// Handed the parent id to chain onto and the export's timestamp, and answers the records to append.
/// A boxed closure rather than a generic because the original's is a plain optional function parameter
/// and a caller writes it inline.
pub type TrailingEntries<'a> = &'a dyn Fn(Option<&str>, &str) -> Vec<JsonValue>;

/// The current branch as JSONL, `serializeSessionBranch`.
///
/// The final newline is part of the format: a session file is read line by line, and a file that does
/// not end in one is repaired on load, so producing it here is what keeps an export a valid session.
#[must_use]
pub fn serialize_session_branch(
    session_manager: &SessionManager,
    now_ms: f64,
    create_trailing_entries: Option<TrailingEntries<'_>>,
) -> String {
    let timestamp = iso_timestamp(now_ms);
    let header = SessionHeader {
        version: Some(CURRENT_SESSION_VERSION),
        id: session_manager.session_id(),
        timestamp: timestamp.clone(),
        cwd: session_manager.cwd(),
        parent_session: None,
    };

    let mut lines: Vec<String> = Vec::new();
    lines.push(header.to_json().to_json_text());

    // Re-chain the branch from the header: an export is a new file, and the first entry is its root.
    let mut parent_id: Option<String> = None;
    for entry in session_manager.branch(None) {
        let mut value = entry.to_json();
        if let JsonValue::Object(object) = &mut value {
            object.insert(
                "parentId",
                match &parent_id {
                    Some(parent) => JsonValue::String(parent.clone()),
                    None => JsonValue::Null,
                },
            );
        }
        lines.push(value.to_json_text());
        parent_id = Some(entry.id().to_owned());
    }

    if let Some(create) = create_trailing_entries {
        for record in create(parent_id.as_deref(), &timestamp) {
            lines.push(record.to_json_text());
        }
    }

    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// Writes the branch to `output_path`, `exportSessionToJsonl`.
///
/// # Errors
///
/// The error creating the directory or writing the file reports.
pub fn export_session_to_jsonl(
    session_manager: &SessionManager,
    output_path: Option<&str>,
    now_ms: f64,
    cwd: &str,
    create_trailing_entries: Option<TrailingEntries<'_>>,
) -> Result<String, String> {
    let options = PathInputOptions::default();
    // The default name is the export's timestamp with `:` and `.` replaced, so a directory of exports
    // sorts chronologically and a name is valid on every platform.
    let default_name = format!(
        "session-{}.jsonl",
        iso_timestamp(now_ms).replace([':', '.'], "-")
    );
    let chosen = output_path.unwrap_or(&default_name);
    let file_path = resolve_path(chosen, cwd, &options);

    if let Some(dir) = Path::new(&file_path).parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)
                .map_err(|error| format!("creating {}: {error}", dir.display()))?;
        }
    }
    let text = serialize_session_branch(session_manager, now_ms, create_trailing_entries);
    std::fs::write(&file_path, text).map_err(|error| format!("writing {file_path}: {error}"))?;
    Ok(file_path)
}
