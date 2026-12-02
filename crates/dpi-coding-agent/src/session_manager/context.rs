// The context builders: what a model is shown, derived from the tree.
// `core/session-manager.ts`'s free functions, which are pure and take entries.
//
// Splitting them out is deliberate: they are the whole of the file's behaviour that does not touch a
// file or a clock, so they are what an oracle can pin without a session directory. The store calls
// them, and so can a caller with entries from anywhere.
//
// The three rules that decide a request, each stated again at its site:
//
//   * **The path is the leaf's ancestry, root first.** A compaction inside it does not truncate the
//     walk; it changes what the walk *contributes*.
//   * **A compaction contributes its summary plus the entries it kept.** Entries before
//     `firstKeptEntryId` are omitted, and so is a system message in that retained range, because the
//     compaction's own `systemMessage` replaces it.
//   * **An older compaction contributes nothing.** `build_context_entries` can retain one whose id
//     falls inside the newest kept range; only the newest, at index zero, is a checkpoint. A port that
//     let it through would show the model two summaries of the same history.

use std::collections::BTreeMap;

use dpi_agent::AgentMessage;
use dpi_ai_core::{JsNumber, JsonValue};

use crate::messages::{BranchSummaryMessage, CompactionSummaryMessage, CustomMessage};
use crate::session_manager::{
    FileEntry, ProjectedSessionEntry, RecordedModel, SessionContext, SessionEntry,
    SessionProjection,
};

/// Every entry by id, for parent lookups.
pub type EntryIndex = BTreeMap<String, SessionEntry>;

/// Builds an id index, or reuses the one a caller already has.
///
/// A caller with a live index (the store) passes it so a projection does not rebuild a map per call;
/// that is the original's `byId` argument too.
#[must_use]
pub fn build_entry_index(entries: &[SessionEntry], by_id: Option<&EntryIndex>) -> EntryIndex {
    match by_id {
        Some(index) => index.clone(),
        None => entries
            .iter()
            .map(|entry| (entry.id().to_owned(), entry.clone()))
            .collect(),
    }
}

/// The path from the root to `leaf_id`, root first, `buildSessionPath`.
///
/// `None` as the leaf id means "the last entry", which is what an unspecified leaf does; an explicit
/// `Some(None)` would be an empty tree. A leaf id that names no entry also falls back to the last
/// entry, which is the original's `leaf ??= entries[entries.length - 1]`.
#[must_use]
pub fn build_session_path(
    entries: &[SessionEntry],
    leaf_id: Option<&str>,
    by_id: Option<&EntryIndex>,
) -> Vec<SessionEntry> {
    let index = build_entry_index(entries, by_id);
    let mut current = leaf_id
        .and_then(|leaf| index.get(leaf).cloned())
        .or_else(|| entries.last().cloned());
    if current.is_none() {
        return Vec::new();
    }

    let mut path = Vec::new();
    while let Some(entry) = current {
        let parent = entry.parent_id().map(str::to_owned);
        path.push(entry);
        current = parent.and_then(|parent| index.get(&parent).cloned());
    }
    path.reverse();
    path
}

/// The thinking level and model the path last recorded, `getSessionContextSettings`.
///
/// An assistant message's own `provider`/`model` counts as a model record, after any explicit
/// `model_change`, because that is the model that actually answered. That is why a session whose model
/// was never changed still knows which one it used.
#[must_use]
pub fn session_context_settings(path: &[SessionEntry]) -> (String, Option<RecordedModel>) {
    let mut thinking_level = "off".to_owned();
    let mut model = None;
    for entry in path {
        match entry {
            SessionEntry::ThinkingLevelChange {
                thinking_level: level,
                ..
            } => thinking_level = level.clone(),
            SessionEntry::ModelChange {
                provider, model_id, ..
            } => {
                model = Some(RecordedModel {
                    provider: provider.clone(),
                    model_id: model_id.clone(),
                });
            }
            SessionEntry::Message { message, .. } => {
                if let Some(recorded) = assistant_message_model(message) {
                    model = Some(recorded);
                }
            }
            _ => {}
        }
    }
    (thinking_level, model)
}

/// The provider and model an assistant message records, when it is one.
fn assistant_message_model(message: &JsonValue) -> Option<RecordedModel> {
    let text = message.to_json_text();
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    if value.get("role").and_then(serde_json::Value::as_str) != Some("assistant") {
        return None;
    }
    Some(RecordedModel {
        provider: value
            .get("provider")
            .and_then(serde_json::Value::as_str)?
            .to_owned(),
        model_id: value
            .get("model")
            .and_then(serde_json::Value::as_str)?
            .to_owned(),
    })
}

/// The newest compaction in a list, `getLatestCompactionEntry`.
#[must_use]
pub fn get_latest_compaction_entry(entries: &[SessionEntry]) -> Option<&SessionEntry> {
    entries
        .iter()
        .rev()
        .find(|entry| matches!(entry, SessionEntry::Compaction { .. }))
}

/// What one entry contributes to a request, `sessionEntryToContextMessages`.
///
/// Three of the original's branches exist because a session file is not validated on read: a system
/// message with no content becomes an empty string, and a user, assistant or tool-result message with
/// no content becomes an empty block list. Those are the repair a load performs, and dropping them
/// would send a request with a `content: undefined` a provider rejects.
///
/// A compaction's `systemMessage`, when it has one, is contributed *before* the summary, because it is
/// the complete prompt state at the boundary.
#[must_use]
pub fn session_entry_to_context_messages(entry: &SessionEntry) -> Vec<AgentMessage> {
    match entry {
        SessionEntry::Message { message, .. } => {
            let mut repaired = message.clone();
            if let JsonValue::Object(object) = &mut repaired {
                let role = object
                    .get("role")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let content_missing = matches!(object.get("content"), None | Some(JsonValue::Null));
                if content_missing {
                    let replacement = if role == "system" { "\"\"" } else { "[]" };
                    if let Ok(value) = JsonValue::parse(replacement) {
                        object.insert("content", value);
                    }
                }
            }
            crate::session_manager::agent_message_from_json(&repaired)
                .into_iter()
                .collect()
        }
        SessionEntry::CustomMessage {
            custom_type,
            content,
            display,
            details,
            timestamp,
            ..
        } => {
            let custom = CustomMessage {
                custom_type: custom_type.clone(),
                content: message_content_from_json(content),
                display: *display,
                details: details.clone(),
                timestamp: JsNumber::new(iso_to_millis(timestamp).unwrap_or(0.0)),
            };
            vec![custom.to_agent_message()]
        }
        SessionEntry::BranchSummary {
            summary,
            from_id,
            timestamp,
            ..
        } if !summary.is_empty() => {
            let branch = BranchSummaryMessage {
                summary: summary.clone(),
                from_id: if from_id.is_empty() {
                    None
                } else {
                    Some(from_id.clone())
                },
                timestamp: JsNumber::new(iso_to_millis(timestamp).unwrap_or(0.0)),
            };
            vec![branch.to_agent_message()]
        }
        SessionEntry::Compaction {
            summary,
            tokens_before,
            timestamp,
            system_message,
            ..
        } => {
            let summary_message = CompactionSummaryMessage {
                summary: summary.clone(),
                tokens_before: *tokens_before as i64,
                timestamp: JsNumber::new(iso_to_millis(timestamp).unwrap_or(0.0)),
            }
            .to_agent_message();
            match system_message {
                Some(system) => crate::session_manager::agent_message_from_json(system)
                    .map(|message| vec![message, summary_message.clone()])
                    .unwrap_or_else(|| vec![summary_message]),
                None => vec![summary_message],
            }
        }
        _ => Vec::new(),
    }
}

/// A custom message's body, from the file's JSON.
fn message_content_from_json(content: &JsonValue) -> crate::messages::MessageContent {
    let text = content.to_json_text();
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(serde_json::Value::String(value)) => crate::messages::MessageContent::Text(value),
        Ok(serde_json::Value::Array(_)) => {
            match serde_json::from_str::<Vec<dpi_ai_core::content::UserContentBlock>>(&text) {
                Ok(blocks) => crate::messages::MessageContent::Blocks(blocks),
                Err(_) => crate::messages::MessageContent::Blocks(Vec::new()),
            }
        }
        _ => crate::messages::MessageContent::Blocks(Vec::new()),
    }
}

/// Parses an ISO-8601 timestamp to milliseconds since the epoch, `new Date(x).getTime()`.
///
/// Only the forms the store writes are accepted - `YYYY-MM-DDTHH:MM:SS.sssZ` and the same without
/// milliseconds - plus a plain integer, which a hand-edited file may hold. Anything else is `None`,
/// which the caller treats as the original's `NaN`.
#[must_use]
pub fn iso_to_millis(text: &str) -> Option<f64> {
    if let Ok(millis) = text.parse::<f64>() {
        return Some(millis);
    }
    let bytes = text.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let year = number(0..4)?;
    let month = number(5..7)?;
    let day = number(8..10)?;
    let hour = number(11..13)?;
    let minute = number(14..16)?;
    let second = number(17..19)?;
    let millis = text
        .get(20..)
        .and_then(|rest| {
            let digits: String = rest
                .chars()
                .take_while(char::is_ascii_digit)
                .take(3)
                .collect();
            if digits.is_empty() {
                None
            } else {
                format!("{digits:0<3}").parse::<i64>().ok()
            }
        })
        .unwrap_or(0);

    let days = days_from_civil(year, month, day);
    let total_ms = ((days * 24 + hour) * 60 + minute) * 60 * 1000 + second * 1000 + millis;
    Some(total_ms as f64)
}

/// Days from 1970-01-01 to a civil date, the standard days-from-civil algorithm.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Projects one entry, applying its context edit, `projectContextEntry`.
///
/// An edit replaces only the *content*, keeping the message's metadata: the role, the timestamp and the
/// provider all survive, because an edit is about what the model is told, not about rewriting history.
/// A `null` replacement omits the entry entirely.
#[must_use]
pub fn project_context_entry(
    entry: &SessionEntry,
    edit: Option<&SessionEntry>,
) -> Vec<AgentMessage> {
    let messages = session_entry_to_context_messages(entry);
    let Some(SessionEntry::ContextEdit { replacement, .. }) = edit else {
        return messages;
    };
    let Some(replacement) = replacement else {
        return Vec::new();
    };
    let replacement_content = replacement
        .get("content")
        .cloned()
        .unwrap_or(JsonValue::Null);

    messages
        .into_iter()
        .map(|message| {
            let Ok(mut value) =
                serde_json::from_str::<serde_json::Value>(&message_to_json_text(&message))
            else {
                return message;
            };
            let role = value
                .get("role")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if !matches!(
                role.as_str(),
                "user" | "assistant" | "toolResult" | "custom"
            ) {
                return message;
            }
            // The original wraps a *string* replacement in one text block for an assistant or a tool
            // result, because those roles require blocks. A string on a user or custom message stays a
            // string, which is what their types admit.
            let content = if matches!(role.as_str(), "assistant" | "toolResult") {
                match &replacement_content {
                    JsonValue::String(text) => {
                        let block = serde_json::json!({ "type": "text", "text": text });
                        JsonValue::parse(&serde_json::json!([block]).to_string())
                            .unwrap_or_default()
                    }
                    other => other.clone(),
                }
            } else {
                replacement_content.clone()
            };
            let Ok(content_json) =
                serde_json::from_str::<serde_json::Value>(&content.to_json_text())
            else {
                return message;
            };
            if let Some(object) = value.as_object_mut() {
                object.insert("content".to_owned(), content_json);
            }
            serde_json::from_str::<AgentMessage>(&value.to_string()).unwrap_or(message)
        })
        .collect()
}

/// An `AgentMessage` as the JSON text the original's `JSON.stringify` would produce.
///
/// `AgentMessage` derives `Serialize` and is `untagged`, so serialising it yields the message object
/// itself - the same text a session file holds.
#[must_use]
pub fn message_to_json_text(message: &AgentMessage) -> String {
    serde_json::to_string(message).unwrap_or_else(|_| "null".to_owned())
}

/// The active, compaction-aware entry list, `buildContextEntries`.
///
/// The retained range starts at the newest compaction's `firstKeptEntryId` and runs to the compaction,
/// and a system message inside it is skipped: the compaction's own `systemMessage` is the prompt state
/// at that point, so keeping an older one would send two.
#[must_use]
pub fn build_context_entries(
    entries: &[SessionEntry],
    leaf_id: Option<&str>,
    by_id: Option<&EntryIndex>,
) -> Vec<SessionEntry> {
    let path = build_session_path(entries, leaf_id, by_id);
    let Some(compaction) = path
        .iter()
        .rev()
        .find(|entry| matches!(entry, SessionEntry::Compaction { .. }))
    else {
        return path;
    };
    let SessionEntry::Compaction {
        first_kept_entry_id,
        ..
    } = compaction
    else {
        unreachable!("the entry was matched as a compaction");
    };

    let Some(compaction_index) = path.iter().position(|entry| entry.id() == compaction.id()) else {
        return path;
    };

    let mut context_entries = vec![compaction.clone()];
    let mut found_first_kept = false;
    for entry in &path[..compaction_index] {
        if entry.id() == first_kept_entry_id {
            found_first_kept = true;
        }
        let is_system_message = matches!(
            entry,
            SessionEntry::Message { message, .. }
                if message.get("role").and_then(|role| role.as_str()) == Some("system")
        );
        if found_first_kept && !is_system_message {
            context_entries.push(entry.clone());
        }
    }
    context_entries.extend(path[compaction_index + 1..].iter().cloned());
    context_entries
}

/// Provenance-preserving, compaction-aware model context, `buildSessionProjection`.
///
/// The edit map is built from the *context* entries, not from the whole file, so an edit that lives on
/// an abandoned branch does not apply to the live one.
#[must_use]
pub fn build_session_projection(
    entries: &[SessionEntry],
    leaf_id: Option<&str>,
    by_id: Option<&EntryIndex>,
) -> SessionProjection {
    let path = build_session_path(entries, leaf_id, by_id);
    let (thinking_level, model) = session_context_settings(&path);
    let context_entries = build_context_entries(entries, leaf_id, by_id);

    let mut edits: BTreeMap<String, SessionEntry> = BTreeMap::new();
    for entry in &context_entries {
        if let SessionEntry::ContextEdit { target_id, .. } = entry {
            edits.insert(target_id.clone(), entry.clone());
        }
    }

    let projected: Vec<ProjectedSessionEntry> = context_entries
        .iter()
        .enumerate()
        .map(|(index, source_entry)| {
            // Only the newest compaction, at index zero, contributes a checkpoint and a summary.
            let messages = if index > 0 && matches!(source_entry, SessionEntry::Compaction { .. }) {
                Vec::new()
            } else {
                project_context_entry(source_entry, edits.get(source_entry.id()))
            };
            ProjectedSessionEntry {
                source_entry: source_entry.clone(),
                messages,
            }
        })
        .collect();

    let messages = projected
        .iter()
        .flat_map(|entry| entry.messages.iter().cloned())
        .collect();
    SessionProjection {
        entries: projected,
        messages,
        thinking_level,
        model,
    }
}

/// The finalized model context, `buildSessionContext`.
#[must_use]
pub fn build_session_context(
    entries: &[SessionEntry],
    leaf_id: Option<&str>,
    by_id: Option<&EntryIndex>,
) -> SessionContext {
    let projection = build_session_projection(entries, leaf_id, by_id);
    SessionContext {
        messages: projection.messages,
        thinking_level: projection.thinking_level,
        model: projection.model,
    }
}

/// The entries of a file that are not the header, `getEntries`'s filter.
#[must_use]
pub fn entries_of(file_entries: &[FileEntry]) -> Vec<SessionEntry> {
    file_entries
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::Entry(entry) => Some(entry.clone()),
            FileEntry::Header(_) => None,
        })
        .collect()
}
