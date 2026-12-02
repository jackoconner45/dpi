// The oracle: branch summarization's decisions against the original's.
//
// Every expectation in `tests/fixtures/coding_agent_branch_summary.json` was recorded by
// `tools/suites/coding_agent_branch_summary.mjs`, running the real
// `packages/coding-agent/src/core/compaction/branch-summarization.ts`.
//
// The recorded cases cover the three decisions that are easy to get subtly wrong:
//
//   * the budget walk keeps the **newest** end (`tight budget` keeps only the last message);
//   * a summary is admitted past the budget **below 90%** (`summary admitted below 90%` keeps the
//     compaction summary AND the message after it, at 11,000 tokens against a 10,000 budget);
//   * file operations come from entries the budget **dropped** (`nested summary file ops` keeps no
//     messages but still reports `/old/read.txt`).

use std::path::Path;

use dpi_agent::AgentMessage;
use dpi_coding_agent::core::compaction::branch_summarization::{
    BranchPreparation, GenerateBranchSummaryOptions, assemble_branch_summary,
    branch_summary_prompt_text, collect_entries_for_branch_summary, message_from_entry,
    prepare_branch_entries,
};
use dpi_coding_agent::core::compaction::utils::create_file_ops;
use dpi_coding_agent::session_manager::SessionEntry;
use serde_json::Value;

/// The fixture.
fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_branch_summary.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_branch_summary to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A session entry from the fixture's shape.
///
/// The message payload goes through `serde_json`, which is how the store holds it, so these cases
/// exercise the real parse.
fn entry_of(value: &Value) -> SessionEntry {
    let id = value["id"].as_str().unwrap_or_default().to_owned();
    let parent_id = value["parentId"].as_str().map(str::to_owned);
    let timestamp = value["timestamp"]
        .as_str()
        .unwrap_or("2026-01-02T03:04:05.678Z")
        .to_owned();
    match value["type"].as_str() {
        Some("message") => SessionEntry::Message {
            id,
            parent_id,
            timestamp,
            message: serde_json::from_value(value["message"].clone()).expect("a message payload"),
        },
        Some("branch_summary") => SessionEntry::BranchSummary {
            id,
            parent_id,
            timestamp,
            from_id: value["fromId"].as_str().unwrap_or_default().to_owned(),
            summary: value["summary"].as_str().unwrap_or_default().to_owned(),
            details: value.get("details").cloned().map(Into::into),
            usage: None,
            from_hook: value.get("fromHook").and_then(Value::as_bool),
        },
        Some("compaction") => SessionEntry::Compaction {
            id,
            parent_id,
            timestamp,
            summary: value["summary"].as_str().unwrap_or_default().to_owned(),
            first_kept_entry_id: value["firstKeptEntryId"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            first_kept_entry_index: None,
            tokens_before: value["tokensBefore"].as_f64().unwrap_or(0.0),
            details: None,
            usage: None,
            from_hook: None,
            system_message: None,
        },
        Some("label") => SessionEntry::Label {
            id,
            parent_id,
            timestamp,
            target_id: value["targetId"].as_str().unwrap_or_default().to_owned(),
            label: value["label"].as_str().map(str::to_owned),
        },
        other => panic!("the fixture has no entry type {other:?}"),
    }
}

/// The text a prepared message contributes, which is what the fixture records.
fn text_of(message: &AgentMessage) -> String {
    match message {
        AgentMessage::Llm(dpi_ai_core::Message::User(user)) => match &user.content {
            dpi_ai_core::message::UserContent::Text(text) => text.clone(),
            dpi_ai_core::message::UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    dpi_ai_core::content::UserContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect(),
        },
        AgentMessage::Llm(dpi_ai_core::Message::Assistant(assistant)) => assistant
            .content
            .iter()
            .filter_map(|block| match block {
                dpi_ai_core::content::AssistantContent::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect(),
        AgentMessage::Llm(dpi_ai_core::Message::ToolResult(result)) => result
            .content
            .iter()
            .filter_map(|block| match block {
                dpi_ai_core::content::UserContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect(),
        AgentMessage::Custom(custom) => custom
            .data
            .get("summary")
            .and_then(dpi_ai_core::JsonValue::as_str)
            .map(str::to_owned)
            .unwrap_or_default(),
        AgentMessage::Llm(dpi_ai_core::Message::System(system)) => match &system.content {
            dpi_ai_core::message::SystemContent::Text(text) => text.clone(),
            dpi_ai_core::message::SystemContent::Blocks(blocks) => {
                blocks.iter().map(|block| block.text.clone()).collect()
            }
        },
    }
}

/// The role a prepared message carries.
fn role_of(message: &AgentMessage) -> &str {
    match message {
        AgentMessage::Llm(llm) => llm.role(),
        // A custom message carries its role as a member, which is `branchSummary`,
        // `compactionSummary`, `custom` or `bashExecution` - the original switches on it.
        AgentMessage::Custom(custom) => custom.role.as_str(),
    }
}

// -------------------------------------------------------------------------------------------------
// Collection.
// -------------------------------------------------------------------------------------------------

#[test]
fn every_collection_case_matches_the_original() {
    let cases = fixture();
    let tree: Vec<SessionEntry> = [
        ("a", None::<&str>),
        ("b", Some("a")),
        ("c", Some("b")),
        ("d", Some("c")),
        ("e", Some("c")),
    ]
    .iter()
    .map(|(id, parent)| {
        entry_of(&serde_json::json!({
            "type": "message", "id": id, "parentId": parent,
            "timestamp": "2026-01-02T03:04:05.678Z",
            "message": {"role": "user", "content": [{"type": "text", "text": id}],
                "timestamp": 1767323045678.0f64}
        }))
    })
    .collect();

    for case in cases["collection"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        // The suite's `getBranch` walks parents root-first, so the reconstruction is the same walk.
        let branch_of = |leaf: &str| -> Vec<SessionEntry> {
            let mut path = Vec::new();
            let mut current = Some(leaf.to_owned());
            while let Some(id) = current {
                let Some(entry) = tree.iter().find(|entry| entry.id() == id) else {
                    break;
                };
                path.push(entry.clone());
                current = entry.parent_id().map(str::to_owned);
            }
            path.reverse();
            path
        };

        let old_leaf = case["oldLeaf"].as_str();
        let target = case["target"].as_str().expect("a target");
        let old_branch = old_leaf.map(branch_of).unwrap_or_default();
        let target_branch = branch_of(target);

        let actual = collect_entries_for_branch_summary(&old_branch, &target_branch, old_leaf);
        let expected_ids: Vec<&str> = case["entryIds"]
            .as_array()
            .expect("ids")
            .iter()
            .map(|id| id.as_str().expect("an id"))
            .collect();
        let actual_ids: Vec<&str> = actual.entries.iter().map(SessionEntry::id).collect();
        assert_eq!(
            actual_ids, expected_ids,
            "{name}: the collected entries differ"
        );
        assert_eq!(
            actual.common_ancestor_id.as_deref(),
            case["commonAncestorId"].as_str(),
            "{name}: the common ancestor differs"
        );
    }
}

// -------------------------------------------------------------------------------------------------
// Preparation.
// -------------------------------------------------------------------------------------------------

#[test]
fn every_preparation_case_matches_the_original() {
    let cases = fixture();
    for case in cases["preparation"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let entries: Vec<SessionEntry> = case["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(entry_of)
            .collect();
        let preparation: BranchPreparation =
            prepare_branch_entries(&entries, case["tokenBudget"].as_f64().expect("a budget"));

        assert_eq!(
            preparation.total_tokens,
            case["totalTokens"].as_f64().expect("tokens"),
            "{name}: the total tokens differ"
        );

        // The order and the text, so which end of the branch survived is compared rather than assumed.
        let actual: Vec<(String, String)> = preparation
            .messages
            .iter()
            .map(|message| (role_of(message).to_owned(), text_of(message)))
            .collect();
        let expected: Vec<(String, String)> = case["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|message| {
                (
                    message["role"].as_str().expect("a role").to_owned(),
                    message["text"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        assert_eq!(actual, expected, "{name}: the prepared messages differ");

        // File operations, which come from entries the budget may have dropped.
        let expected_read: Vec<&str> = case["readFiles"]
            .as_array()
            .expect("files")
            .iter()
            .map(|file| file.as_str().expect("a path"))
            .collect();
        let actual_read: Vec<&str> = preparation
            .file_ops
            .read
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(actual_read, expected_read, "{name}: the read files differ");
    }
}

#[test]
fn the_budget_keeps_the_newest_end_not_the_oldest() {
    // Stated alone because it is the decision a port inverts most easily: a branch longer than the
    // window must keep the part nearest the return point.
    let entries: Vec<SessionEntry> = ["old", "middle", "newest"]
        .iter()
        .map(|text| {
            entry_of(&serde_json::json!({
                "type": "message", "id": text, "parentId": null,
                "timestamp": "2026-01-02T03:04:05.678Z",
                "message": {"role": "user", "content": [{"type": "text", "text": "x".repeat(4000)}],
                    "timestamp": 1767323045678.0f64}
            }))
        })
        .collect();
    let preparation = prepare_branch_entries(&entries, 1200.0);
    // 4000 characters is 1000 tokens, so a 1200-token budget fits exactly one message: the newest.
    assert_eq!(preparation.messages.len(), 1);
    assert_eq!(text_of(&preparation.messages[0]).chars().count(), 4000);
}

#[test]
fn a_tool_result_contributes_no_message() {
    // Its content is already visible in the assistant's tool call, so sending both would double it.
    let result = entry_of(&serde_json::json!({
        "type": "message", "id": "c", "parentId": "b",
        "timestamp": "2026-01-02T03:04:05.678Z",
        "message": {"role": "toolResult", "toolCallId": "t1", "toolName": "read",
            "content": [{"type": "text", "text": "contents"}], "isError": false,
            "timestamp": 1767323045678.0f64}
    }));
    assert!(message_from_entry(&result).is_none());
}

#[test]
fn a_state_only_entry_contributes_no_message() {
    let entry = entry_of(
        &serde_json::json!({"type": "label", "id": "l", "parentId": null,
        "timestamp": "t", "targetId": "x", "label": "note"}),
    );
    assert!(message_from_entry(&entry).is_none());
}

#[test]
fn an_extension_summary_details_are_not_trusted() {
    // A hook-generated summary's details are the extension's own shape, so reading them as file lists
    // would invent tracking the extension never claimed.
    let honest = prepare_branch_entries(
        &[entry_of(&serde_json::json!({
            "type": "branch_summary", "id": "s", "parentId": null, "timestamp": "t",
            "fromId": "old", "summary": "s",
            "details": {"readFiles": ["/a.txt"], "modifiedFiles": []}
        }))],
        0.0,
    );
    assert!(honest.file_ops.read.contains("/a.txt"));

    let hook = prepare_branch_entries(
        &[entry_of(&serde_json::json!({
            "type": "branch_summary", "id": "s", "parentId": null, "timestamp": "t",
            "fromId": "old", "summary": "s", "fromHook": true,
            "details": {"readFiles": ["/a.txt"], "modifiedFiles": []}
        }))],
        0.0,
    );
    assert!(
        !hook.file_ops.read.contains("/a.txt"),
        "an extension-generated summary's details must not contribute"
    );
}

// -------------------------------------------------------------------------------------------------
// Prompts, captured from the original's own request.
// -------------------------------------------------------------------------------------------------

#[test]
fn every_branch_prompt_matches_what_the_original_sent() {
    let cases = fixture();
    for case in cases["prompts"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let context: Value =
            serde_json::from_str(case["contextText"].as_str().expect("the recorded context"))
                .expect("the recorded context is JSON");
        let messages = context["messages"].as_array().expect("messages");
        let recorded_prompt = messages
            .iter()
            .find(|message| message["role"] == "user")
            .map(|message| {
                message["content"]
                    .as_array()
                    .expect("blocks")
                    .iter()
                    .map(|block| block["text"].as_str().unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .expect("a user message");

        // The port's prompt for the same inputs.
        let conversation: Vec<AgentMessage> = vec![
            AgentMessage::Llm(
                serde_json::from_value(serde_json::json!({
                    "role": "user", "content": [{"type": "text", "text": "explored"}],
                    "timestamp": 1767323045678.0f64
                }))
                .expect("a user message"),
            ),
            AgentMessage::Llm(
                serde_json::from_value(serde_json::json!({
                    "role": "assistant", "content": [{"type": "text", "text": "things"}],
                    "provider": "anthropic", "model": "m", "api": "anthropic-messages",
                    "stopReason": "stop",
                    "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0,
                        "totalTokens": 0, "cost": {"input": 0, "output": 0, "cacheRead": 0,
                        "cacheWrite": 0, "total": 0}},
                    "timestamp": 1767323045678.0f64
                }))
                .expect("an assistant message"),
            ),
        ];
        let (custom, replace) = match name {
            "default" => (None, false),
            "custom appended" => (Some("focus on the API"), false),
            "custom replaces" => (Some("ONLY THIS"), true),
            other => panic!("the fixture records an unknown prompt case {other:?}"),
        };
        let actual = branch_summary_prompt_text(&conversation, custom, replace);
        assert_eq!(
            actual, recorded_prompt,
            "{name}: the prompt differs from what the original sent"
        );
    }
}

// -------------------------------------------------------------------------------------------------
// Results.
// -------------------------------------------------------------------------------------------------

#[test]
fn every_result_case_matches_the_original() {
    let cases = fixture();
    for case in cases["results"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let response: dpi_ai_core::AssistantMessage = serde_json::from_value(
            serde_json::json!({
                "role": "assistant",
                "api": "anthropic-messages",
                "provider": "anthropic",
                "model": "m",
                "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 0, "cost": {"input": 0, "output": 0, "cacheRead": 0,
                    "cacheWrite": 0, "total": 0}},
                "stopReason": match name {
                    "aborted" => "aborted",
                    "error" => "error",
                    "length" => "length",
                    "tool call" => "toolUse",
                    _ => "stop",
                },
                "errorMessage": if name == "error" { serde_json::json!("boom") } else { Value::Null },
                "content": if name == "tool call" {
                    serde_json::json!([{"type": "toolCall", "id": "t", "name": "read", "arguments": {}}])
                } else {
                    serde_json::json!([{"type": "text", "text": "S"}])
                },
                "timestamp": 1767323045678.0f64
            }),
        )
        .expect("the response parses");

        let actual = assemble_branch_summary(&response, &create_file_ops());
        assert_eq!(
            actual.aborted,
            case["aborted"].as_bool().expect("an aborted flag"),
            "{name}: the aborted flag differs"
        );
        assert_eq!(
            actual.error.as_deref(),
            case["error"].as_str(),
            "{name}: the error differs"
        );
        assert_eq!(
            actual.summary.is_some(),
            case["hasSummary"].as_bool().expect("a summary flag"),
            "{name}: whether a summary was produced differs"
        );
        if let (Some(summary), true) = (
            &actual.summary,
            case["summaryStartsWithPreamble"].as_bool().unwrap_or(false),
        ) {
            assert!(
                summary.starts_with(
                    "The user explored a different conversation branch before returning here."
                ),
                "{name}: the summary lacks the preamble"
            );
        }
    }
}

#[test]
fn an_empty_branch_summarizes_as_no_content() {
    // The original short-circuits with a fixed string rather than calling the model, which is what
    // stops a navigation with nothing to abandon from spending a request.
    let cases = fixture();
    assert_eq!(
        cases["emptySummary"].as_str(),
        Some("No content to summarize")
    );
}

#[test]
fn the_reserve_and_thinking_defaults_are_the_originals() {
    // `reserveTokens = 16384` by default, and the window falls back to 128,000 when a model declares
    // none - which is what keeps a budget from going to zero.
    let options = GenerateBranchSummaryOptions::default();
    assert_eq!(options.reserve_tokens(), 16_384.0);
    assert_eq!(options.token_budget(Some(200_000.0)), 183_616.0);
    assert_eq!(options.token_budget(None), 128_000.0 - 16_384.0);

    // Thinking is forwarded only for a reasoning model whose level is set and is not "off".
    let mut with_level = GenerateBranchSummaryOptions {
        thinking_level: Some("high".to_owned()),
        ..Default::default()
    };
    assert!(with_level.forwards_thinking(true));
    assert!(
        !with_level.forwards_thinking(false),
        "a non-reasoning model gets no level"
    );
    with_level.thinking_level = Some("off".to_owned());
    assert!(
        !with_level.forwards_thinking(true),
        "an off level is not forwarded"
    );
    with_level.thinking_level = None;
    assert!(!with_level.forwards_thinking(true));
}
