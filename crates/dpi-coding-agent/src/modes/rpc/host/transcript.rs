// The transcript's wire projection: entries, the tree, the statistics, and the command list.
//
// `get_entries`, `get_tree`, `get_session_stats` and `get_commands` report the host's own objects in
// the original. This module is the one place that turns them into the protocol's JSON, so the member
// order matches `session-manager.ts`'s entry shapes and a reader can check a shape without hunting.
//
// ## Where the entries come from
//
// The session layer hands this module a `SessionStore`, and its entry view keeps only the id and the
// payloads the session reads: it drops the file's `timestamp`, a compaction's `firstKeptEntryId` and
// `tokensBefore`, a branch summary's `fromId`, a usage entry's `kind`, and it cannot answer a tree
// node's label. The store's file has all of them, and the store writes every entry to it as it
// appends, so the transcript is read back from the file (`session_manager::store::SessionTranscript`)
// and only a session the file cannot account for falls back to the view, which is lossy by
// construction: `transcript()` names the two states and why they are the view's.

use std::collections::HashMap;

use dpi_agent::AgentMessage;
use dpi_ai_core::{JsNumber, JsonObject, JsonValue};

use crate::core::agent_session::config::{ContextUsage, ModelCycleResult, SessionStats};
use crate::core::agent_session::events::CompactionResult;
use crate::core::agent_session::extensions::RegisteredCommand;
use crate::core::agent_session::seams::{PromptTemplate, SessionEntry, SessionStore, Skill};
use crate::core::source_info::{SyntheticSourceInfoOptions, create_synthetic_source_info};
use crate::modes::rpc::rpc_types::RpcCommandSource;
use crate::session_manager::store::SessionTranscript;
use crate::utils::paths::host_path_platform;

/// The JSON form of a serialisable value, parsed back through text.
///
/// `JsonValue` keeps object members in insertion order, which is the wire; `serde_json::Value` does
/// not without its optional `preserve_order` feature. Round-tripping through the serializer gives the
/// original's member order for free, which is what `modes/json_event.rs` does for the same reason.
pub(super) fn wire_json<T: serde::Serialize>(value: &T) -> JsonValue {
    let text = serde_json::to_string(value).expect("a serialisable value writes JSON");
    JsonValue::parse(&text).expect("the serializer's own output is JSON")
}

/// Every transcript entry, in append order.
pub(super) fn entries(store: &dyn SessionStore) -> Vec<JsonValue> {
    match transcript(store) {
        Some(transcript) => transcript.entries_json(),
        None => view_entries(store),
    }
}

/// The transcript as a tree, which is the entries grouped by their parent.
pub(super) fn tree(store: &dyn SessionStore) -> Vec<JsonValue> {
    match transcript(store) {
        Some(transcript) => transcript.tree_json(),
        None => view_tree(store),
    }
}

/// The store's entries as its file holds them, or `None` when the file cannot answer for them.
///
/// The file is the store's own write, in the store's order, so it answers for the session whenever
/// its ids are the store's entries. Two states disagree, and in both the view is all the seam has:
///
///   * **Nothing has been flushed.** The file appears at the first user or assistant message, so a
///     session that has only recorded a model or thinking-level change has no file yet, and the view
///     is the only place those entries exist.
///   * **The store dropped an entry.** A view entry whose payload this build cannot parse (an
///     unknown thinking level, say) is not in `SessionStore::entries` at all, and a transcript the
///     store does not have must not be reported as its own.
fn transcript(store: &dyn SessionStore) -> Option<SessionTranscript> {
    let transcript = SessionTranscript::read(&store.session_file()?, host_path_platform())?;
    let view: Vec<String> = store
        .entries()
        .iter()
        .map(|entry| entry.id().to_owned())
        .collect();
    transcript
        .ids()
        .eq(view.iter().map(String::as_str))
        .then_some(transcript)
}

/// Every transcript entry, in append order, as far as the session's entry view knows it.
fn view_entries(store: &dyn SessionStore) -> Vec<JsonValue> {
    projected(store)
        .into_iter()
        .map(|entry| entry.json)
        .collect()
}

/// The transcript as a tree, built from the session's entry view.
///
/// The original builds one node per entry and appends each to its parent's children, treating an entry
/// whose parent is missing as a root; children are in timestamp order, which for an append-only file is
/// append order. A node's label is absent, for the reason the module docs give.
fn view_tree(store: &dyn SessionStore) -> Vec<JsonValue> {
    let entries = projected(store);
    // One pass over the ids, so a long transcript is grouped linearly rather than searched per entry.
    let index_by_id: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.id.as_str(), index))
        .collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    let mut roots: Vec<usize> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let parent_index = entry
            .parent
            .as_deref()
            .and_then(|parent| index_by_id.get(parent).copied())
            // An entry that names itself is a root, which is the original's second root rule.
            .filter(|parent_index| *parent_index != index);
        match parent_index {
            // An orphan is a root too: the original's broken-parent-chain rule.
            Some(parent_index) => children[parent_index].push(index),
            None => roots.push(index),
        }
    }
    roots
        .iter()
        .map(|index| node_json(&entries, &children, *index))
        .collect()
}

/// One entry of the transcript as the tree and the list need it.
struct Projected {
    id: String,
    parent: Option<String>,
    json: JsonValue,
}

/// One `{ entry, children }` node.
fn node_json(entries: &[Projected], children: &[Vec<usize>], index: usize) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("entry", entries[index].json.clone());
    object.insert(
        "children",
        JsonValue::Array(
            children[index]
                .iter()
                .map(|child| node_json(entries, children, *child))
                .collect(),
        ),
    );
    JsonValue::Object(object)
}

/// Each entry with its wire object and its parent's id.
fn projected(store: &dyn SessionStore) -> Vec<Projected> {
    store
        .entries()
        .into_iter()
        .map(|entry| {
            let parent = store.parent_of(entry.id());
            let json = entry_json(&entry, parent.as_deref());
            Projected {
                id: entry.id().to_owned(),
                parent,
                json,
            }
        })
        .collect()
}

/// One entry's wire object, in `session-manager.ts`'s member order where the view can supply it.
fn entry_json(entry: &SessionEntry, parent_id: Option<&str>) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("type", entry.kind().to_owned());
    object.insert("id", entry.id().to_owned());
    object.insert(
        "parentId",
        parent_id.map_or(JsonValue::Null, |parent| {
            JsonValue::String(parent.to_owned())
        }),
    );
    match entry {
        SessionEntry::Message { message, .. } => {
            object.insert("message", wire_json(message));
        }
        SessionEntry::ThinkingLevelChange { level, .. } => {
            object.insert("thinkingLevel", dpi_ai::models::thinking_level_name(*level));
        }
        SessionEntry::ModelChange {
            provider, model_id, ..
        } => {
            object.insert("provider", provider.clone());
            object.insert("modelId", model_id.clone());
        }
        SessionEntry::Compaction { summary, usage, .. } => {
            object.insert("summary", summary.clone());
            if let Some(usage) = usage {
                object.insert("usage", wire_json(usage));
            }
        }
        SessionEntry::BranchSummary { summary, usage, .. } => {
            object.insert("summary", summary.clone());
            if let Some(usage) = usage {
                object.insert("usage", wire_json(usage));
            }
        }
        SessionEntry::ContextEdit {
            target_id,
            replacement,
            ..
        } => {
            object.insert("targetId", target_id.clone());
            object.insert(
                "replacement",
                replacement.clone().unwrap_or(JsonValue::Null),
            );
        }
        SessionEntry::Usage {
            provider,
            model,
            usage,
            ..
        } => {
            object.insert("provider", provider.clone());
            object.insert("model", model.clone());
            object.insert("usage", wire_json(usage));
        }
        SessionEntry::Other { .. } => {}
    }
    JsonValue::Object(object)
}

/// Every transcript message, in order.
pub(super) fn messages(messages: &[AgentMessage]) -> Vec<JsonValue> {
    messages.iter().map(wire_json).collect()
}

/// `cycleModel`'s result: the new model, its level, and whether the cycle used `--models`.
pub(super) fn cycle_result(result: &ModelCycleResult) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("model", wire_json(&result.model));
    object.insert(
        "thinkingLevel",
        dpi_ai::models::thinking_level_name(result.thinking_level),
    );
    object.insert("isScoped", result.is_scoped);
    JsonValue::Object(object)
}

/// `compact`'s result, in `CompactionResult`'s declaration order.
pub(super) fn compaction_result(result: &CompactionResult) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("summary", result.summary.clone());
    object.insert("firstKeptEntryId", result.first_kept_entry_id.clone());
    object.insert("tokensBefore", JsNumber::new(result.tokens_before));
    object.insert(
        "estimatedTokensAfter",
        JsNumber::new(result.estimated_tokens_after),
    );
    if let Some(usage) = &result.usage {
        object.insert("usage", wire_json(usage));
    }
    if let Some(details) = &result.details {
        object.insert("details", details.clone());
    }
    JsonValue::Object(object)
}

/// `getSessionStats`' payload.
pub(super) fn stats(stats: &SessionStats) -> JsonValue {
    let mut object = JsonObject::new();
    if let Some(file) = &stats.session_file {
        object.insert("sessionFile", file.clone());
    }
    object.insert("sessionId", stats.session_id.clone());
    object.insert("userMessages", JsNumber::new(stats.user_messages as f64));
    object.insert(
        "assistantMessages",
        JsNumber::new(stats.assistant_messages as f64),
    );
    object.insert("toolCalls", JsNumber::new(stats.tool_calls as f64));
    object.insert("toolResults", JsNumber::new(stats.tool_results as f64));
    object.insert("totalMessages", JsNumber::new(stats.total_messages as f64));
    let mut tokens = JsonObject::new();
    tokens.insert("input", JsNumber::new(stats.tokens.input));
    tokens.insert("output", JsNumber::new(stats.tokens.output));
    tokens.insert("cacheRead", JsNumber::new(stats.tokens.cache_read));
    tokens.insert("cacheWrite", JsNumber::new(stats.tokens.cache_write));
    tokens.insert("total", JsNumber::new(stats.tokens.total()));
    object.insert("tokens", JsonValue::Object(tokens));
    object.insert("cost", JsNumber::new(stats.cost));
    if let Some(usage) = &stats.context_usage {
        object.insert("contextUsage", context_usage(usage));
    }
    JsonValue::Object(object)
}

/// `ContextUsage`: `tokens` and `percent` are `null` when the figure is unknown, not absent.
fn context_usage(usage: &ContextUsage) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert(
        "tokens",
        usage.tokens.map_or(JsonValue::Null, |tokens| {
            JsonValue::Number(JsNumber::new(tokens))
        }),
    );
    object.insert("contextWindow", JsNumber::new(usage.context_window));
    object.insert(
        "percent",
        usage.percent.map_or(JsonValue::Null, |percent| {
            JsonValue::Number(JsNumber::new(percent))
        }),
    );
    JsonValue::Object(object)
}

/// One command an extension registered.
///
/// The provenance is the command's own `sourceInfo`, which is the extension file's: the original reports
/// `command.sourceInfo`, so a client sees the real path, scope and package rather than a label the host
/// invented.
pub(super) fn extension_command(command: &RegisteredCommand) -> RpcCommandSource {
    RpcCommandSource {
        name: command.name.clone(),
        description: Some(command.description.clone()),
        source_info: command.source_info.to_json(),
    }
}

/// One file-based prompt template.
///
/// A [`PromptTemplate`] keeps its name, description and body but not the file it came from, so the
/// provenance names the template rather than a path: the seam has nothing better to report. The
/// resource loader does hold each template's real `SourceInfo`
/// (`core::prompt_templates::PromptTemplate::source_info`); it is dropped on the way into the seam,
/// and carrying it through `seams::PromptTemplate` would let this function report it.
pub(super) fn template_command(template: &PromptTemplate) -> RpcCommandSource {
    RpcCommandSource {
        name: template.name.clone(),
        description: Some(template.description.clone()),
        // The file the template was discovered in, with the package or directory provenance the
        // resource loader recorded; a template the host built itself has none.
        source_info: template.source_info.as_ref().map_or_else(
            || {
                create_synthetic_source_info(
                    &format!("<prompt:{}>", template.name),
                    &SyntheticSourceInfoOptions::new("local"),
                )
                .to_json()
            },
            |info| info.clone().to_json(),
        ),
    }
}

/// One skill, whose real file path and directory the seam does keep.
pub(super) fn skill_command(skill: &Skill) -> RpcCommandSource {
    let mut options = SyntheticSourceInfoOptions::new("local");
    options.base_dir = Some(skill.base_dir.clone());
    RpcCommandSource {
        name: skill.name.clone(),
        description: Some(skill.description.clone()),
        // The skill's own record: `auto`/`user` under the discovered roots, or the package it came
        // from, as `findSourceInfoForPath` assigns it.
        source_info: skill.source_info.as_ref().map_or_else(
            || create_synthetic_source_info(&skill.file_path, &options).to_json(),
            |info| info.clone().to_json(),
        ),
    }
}
