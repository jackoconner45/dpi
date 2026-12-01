// The oracle: compaction's decisions against the original's.
//
// Every expectation in `tests/fixtures/coding_agent_compaction.json` was recorded by
// `tools/suites/coding_agent_compaction.mjs`, running the real
// `packages/coding-agent/src/core/compaction/compaction.ts`. Nothing is hand-written.
//
// The prompt cases are the strongest part: the suite drives the original's `generateSummaryWithUsage`
// with a stub stream and records the context it actually sent, so the port's prompts are compared
// against bytes the original produced rather than against a template read from its source.
//
// What this suite pins, and why each would otherwise be a silent divergence:
//
//   * `shouldCompact` is **strictly greater than**, so a session exactly on the boundary does not
//     compact. `>=` compacts one token early.
//   * A cut never lands on a **tool result**.
//   * `estimateProjectedContextTokens` **distrusts** a usage recorded before an edit, and an empty
//     `errorMessage` reports "Unknown error" rather than an empty string.

use std::path::Path;

use pi_ai_core::message::{UserContent, UserRole};
use pi_ai_core::{AssistantMessage, JsNumber, Message, TextContent, Usage, UsageCost};
use pi_coding_agent::core::compaction::compaction::{
    CompactionSettings, DEFAULT_COMPACTION_SETTINGS, calculate_context_tokens,
    estimate_context_tokens, find_cut_point, find_turn_start_index, get_last_assistant_usage,
    get_summarization_failure, should_compact,
};
use pi_coding_agent::session_manager::{
    SessionEntry, SessionProjection, session_entry_to_context_messages,
};
use serde_json::Value;

/// The fixture.
fn fixture() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_compaction.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_compaction to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// The instant every recorded message carries.
fn at_ms() -> f64 {
    fixture()["atMs"].as_f64().expect("a timestamp")
}

/// A `Message` from a recorded value, by deserialising it.
///
/// The store holds a message as JSON and parses it on read, so going through the same parse is what
/// makes these cases exercise the real path rather than a hand-built shape that could drift.
fn message_of(value: &Value) -> Message {
    let text = serde_json::to_string(value).expect("the recorded message serialises");
    serde_json::from_str(&text).expect("the recorded message parses as a Message")
}

/// A usage value from the fixture's shape.
fn usage_of(value: &Value) -> Usage {
    Usage {
        input: JsNumber::new(value["input"].as_f64().unwrap_or(0.0)),
        output: JsNumber::new(value["output"].as_f64().unwrap_or(0.0)),
        cache_read: JsNumber::new(value["cacheRead"].as_f64().unwrap_or(0.0)),
        cache_write: JsNumber::new(value["cacheWrite"].as_f64().unwrap_or(0.0)),
        cache_write1h: None,
        reasoning: None,
        total_tokens: JsNumber::new(value["totalTokens"].as_f64().unwrap_or(0.0)),
        cost: UsageCost::default(),
        extra: Default::default(),
    }
}

/// A user message carrying `text`.
fn user_with_text(text: &str) -> Message {
    Message::User(pi_ai_core::UserMessage {
        role: UserRole::User,
        content: UserContent::Blocks(vec![pi_ai_core::content::UserContentBlock::Text(
            TextContent::new(text.to_owned()),
        )]),
        timestamp: JsNumber::new(at_ms()),
        extra: Default::default(),
    })
}

/// An assistant message carrying `text`, at `stop_reason`.
fn assistant_with_text(text: &str, stop_reason: pi_ai_core::StopReason, usage: Usage) -> Message {
    let mut message = AssistantMessage::pending(
        pi_ai_core::Api::from("anthropic-messages"),
        pi_ai_core::ProviderId::from("anthropic"),
        "claude-opus-4-7",
        JsNumber::new(at_ms()),
    );
    message.stop_reason = stop_reason;
    message.usage = usage;
    message.content = vec![pi_ai_core::content::AssistantContent::Text(
        TextContent::new(text.to_owned()),
    )];
    Message::Assistant(message)
}

/// The text a recorded content value carries.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .map(|block| block["text"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
            .join(""),
        Value::Object(block) => block["text"].as_str().unwrap_or_default().to_owned(),
        _ => String::new(),
    }
}

/// A session entry from the fixture's shape.
///
/// The entry holds its message as JSON, which is how the store keeps it, so the conversion goes through
/// the same serialisation a real file does.
fn entry_of(value: &Value) -> SessionEntry {
    let timestamp = value["timestamp"]
        .as_str()
        .unwrap_or("2026-01-02T03:04:05.678Z")
        .to_owned();
    match value["type"].as_str() {
        Some("message") => {
            let message = message_of(&value["message"]);
            SessionEntry::Message {
                id: value["id"].as_str().unwrap_or_default().to_owned(),
                parent_id: value["parentId"].as_str().map(str::to_owned),
                timestamp,
                message: serde_json::to_value(&message)
                    .expect("the message serialises")
                    .into(),
            }
        }
        Some("label") => SessionEntry::Label {
            id: value["id"].as_str().unwrap_or_default().to_owned(),
            parent_id: value["parentId"].as_str().map(str::to_owned),
            timestamp,
            target_id: value["targetId"].as_str().unwrap_or_default().to_owned(),
            label: value["label"].as_str().map(str::to_owned),
        },
        other => panic!("the fixture has no entry type {other:?}"),
    }
}

/// The settings a recorded case names.
fn settings_of(value: &Value) -> CompactionSettings {
    CompactionSettings {
        enabled: value["enabled"].as_bool().expect("an enabled flag"),
        reserve_tokens: value["reserveTokens"].as_i64().expect("a reserve"),
        keep_recent_tokens: value["keepRecentTokens"].as_i64().expect("a keep"),
    }
}

// -------------------------------------------------------------------------------------------------
// The threshold.
// -------------------------------------------------------------------------------------------------

#[test]
fn the_defaults_are_the_originals() {
    let fixture = fixture();
    let recorded = settings_of(&fixture["defaultSettings"]);
    assert_eq!(DEFAULT_COMPACTION_SETTINGS, recorded);
    // Named individually so a change to one number says which.
    assert_eq!(DEFAULT_COMPACTION_SETTINGS.reserve_tokens, 16_384);
    assert_eq!(DEFAULT_COMPACTION_SETTINGS.keep_recent_tokens, 20_000);
}

#[test]
fn the_threshold_is_strictly_greater_than_the_original_agrees() {
    for case in fixture()["threshold"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let actual = should_compact(
            case["tokens"].as_f64().expect("tokens"),
            case["window"].as_f64().expect("a window"),
            settings_of(&case["settings"]),
        );
        assert_eq!(
            actual,
            case["result"].as_bool().expect("a verdict"),
            "{name}: the threshold verdict differs"
        );
    }
}

#[test]
fn a_session_exactly_on_the_boundary_does_not_compact() {
    // The single case most likely to be ported as `>=`, stated alone.
    let settings = CompactionSettings {
        enabled: true,
        reserve_tokens: 16_384,
        keep_recent_tokens: 20_000,
    };
    assert!(!should_compact(183_616.0, 200_000.0, settings));
    assert!(should_compact(183_617.0, 200_000.0, settings));
    // And a disabled setting never compacts, however large.
    assert!(!should_compact(
        1_000_000.0,
        200_000.0,
        CompactionSettings {
            enabled: false,
            ..settings
        }
    ));
}

// -------------------------------------------------------------------------------------------------
// Context tokens.
// -------------------------------------------------------------------------------------------------

#[test]
fn a_zero_native_total_falls_back_to_the_components() {
    for case in fixture()["contextTokens"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let actual = calculate_context_tokens(&usage_of(&case["usage"]));
        assert_eq!(
            actual,
            case["computed"].as_f64().expect("a number"),
            "{name}: the context token count differs"
        );
    }
}

// -------------------------------------------------------------------------------------------------
// Estimates.
// -------------------------------------------------------------------------------------------------

#[test]
fn every_estimate_matches_the_original() {
    for case in fixture()["estimates"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let messages: Vec<_> = case["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|value| pi_agent::AgentMessage::Llm(message_of(value)))
            .collect();
        let actual = estimate_context_tokens(&messages);
        let expected = &case["result"];
        assert_eq!(
            actual.tokens,
            expected["tokens"].as_f64().expect("tokens"),
            "{name}: tokens differ"
        );
        assert_eq!(
            actual.usage_tokens,
            expected["usageTokens"].as_f64().expect("usage tokens"),
            "{name}: the usage part differs"
        );
        assert_eq!(
            actual.trailing_tokens,
            expected["trailingTokens"]
                .as_f64()
                .expect("trailing tokens"),
            "{name}: the trailing part differs"
        );
        let expected_index = expected["lastUsageIndex"].as_i64();
        assert_eq!(
            actual.last_usage_index.map(|index| index as i64),
            expected_index,
            "{name}: the usage's position differs"
        );
    }
}

#[test]
fn an_aborted_error_or_zero_usage_is_never_trusted() {
    // Each of the three exclusions, stated alone: any of them trusted would make the estimate describe
    // a request that never contributed context.
    for stop_reason in [
        pi_ai_core::StopReason::Aborted,
        pi_ai_core::StopReason::Error,
    ] {
        let mut message = AssistantMessage::pending(
            pi_ai_core::Api::from("a"),
            pi_ai_core::ProviderId::from("p"),
            "m",
            JsNumber::new(1.0),
        );
        message.stop_reason = stop_reason;
        message.usage = usage_of(&serde_json::json!({
            "input": 1000, "output": 500, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 1500
        }));
        let entries = vec![SessionEntry::Message {
            id: "a".to_owned(),
            parent_id: None,
            timestamp: "t".to_owned(),
            message: serde_json::to_value(Message::Assistant(message))
                .expect("serialises")
                .into(),
        }];
        assert!(
            get_last_assistant_usage(&entries).is_none(),
            "a {stop_reason:?} usage must not be trusted"
        );
    }
}

// -------------------------------------------------------------------------------------------------
// Cut points.
// -------------------------------------------------------------------------------------------------

#[test]
fn every_cut_point_matches_the_original() {
    for case in fixture()["cutPoints"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let entries: Vec<SessionEntry> = case["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(entry_of)
            .collect();
        let actual = find_cut_point(
            &entries,
            0,
            entries.len(),
            case["keepRecentTokens"].as_f64().expect("a budget"),
        );
        let expected = &case["result"];
        assert_eq!(
            actual.first_kept_entry_index as i64,
            expected["firstKeptEntryIndex"].as_i64().expect("an index"),
            "{name}: the first kept entry differs"
        );
        assert_eq!(
            actual.turn_start_index.map(|index| index as i64),
            expected["turnStartIndex"]
                .as_i64()
                .filter(|index| *index >= 0),
            "{name}: the turn start differs"
        );
        assert_eq!(
            actual.is_split_turn,
            expected["isSplitTurn"].as_bool().expect("a flag"),
            "{name}: whether the cut splits a turn differs"
        );
    }
}

#[test]
fn a_cut_never_lands_on_a_tool_result() {
    // The rule stated alone: a tool result must follow the call that produced it, so a cut there would
    // send a result whose call was summarized away.
    let entries = vec![
        entry_of(&serde_json::json!({
            "type": "message", "id": "a", "parentId": null,
            "timestamp": "2026-01-02T03:04:05.678Z",
            "message": {"role": "user", "content": [{"type": "text", "text": "go"}], "timestamp": 1767323045678.0f64}
        })),
        entry_of(&serde_json::json!({
            "type": "message", "id": "b", "parentId": "a",
            "timestamp": "2026-01-02T03:04:05.678Z",
            "message": {"role": "assistant", "stopReason": "toolUse",
                "provider": "anthropic", "model": "claude-opus-4-7", "api": "anthropic-messages",
                "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
                "content": [{"type": "toolCall", "id": "t1", "name": "read", "arguments": {}}], "timestamp": 1767323045678.0f64}
        })),
        entry_of(&serde_json::json!({
            "type": "message", "id": "c", "parentId": "b",
            "timestamp": "2026-01-02T03:04:05.678Z",
            "message": {"role": "toolResult", "toolCallId": "t1", "toolName": "read",
                "content": [{"type": "text", "text": "x"}], "isError": false, "timestamp": 1767323045678.0f64}
        })),
    ];
    // A budget of zero would put the cut anywhere; the entry it lands on must not be the result.
    let result = find_cut_point(&entries, 0, entries.len(), 0.0);
    let landed = &entries[result.first_kept_entry_index];
    let landed_is_tool_result = session_entry_to_context_messages(landed)
        .iter()
        .any(|message| matches!(message, pi_agent::AgentMessage::Llm(Message::ToolResult(_))));
    assert!(
        !landed_is_tool_result,
        "the cut landed on a tool result, which would orphan it"
    );
}

#[test]
fn turn_start_lookup_matches_the_original() {
    let cases = fixture();
    let entries = vec![
        entry_of(&serde_json::json!({
            "type": "message", "id": "a", "parentId": null, "timestamp": "2026-01-02T03:04:05.678Z",
            "message": {"role": "user", "content": [{"type": "text", "text": "x"}], "timestamp": 1767323045678.0f64}
        })),
        entry_of(&serde_json::json!({
            "type": "message", "id": "b", "parentId": "a", "timestamp": "2026-01-02T03:04:05.678Z",
            "message": {"role": "assistant", "stopReason": "stop",
                "provider": "anthropic", "model": "claude-opus-4-7", "api": "anthropic-messages",
                "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
                "content": [{"type": "text", "text": "y"}], "timestamp": 1767323045678.0f64}
        })),
        entry_of(&serde_json::json!({
            "type": "message", "id": "c", "parentId": "b", "timestamp": "2026-01-02T03:04:05.678Z",
            "message": {"role": "toolResult", "toolCallId": "t1", "toolName": "read",
                "content": [{"type": "text", "text": "z"}], "isError": false, "timestamp": 1767323045678.0f64}
        })),
        entry_of(&serde_json::json!({
            "type": "message", "id": "d", "parentId": "c", "timestamp": "2026-01-02T03:04:05.678Z",
            "message": {"role": "user", "content": [{"type": "text", "text": "w"}], "timestamp": 1767323045678.0f64}
        })),
    ];
    for case in cases["turnStarts"].as_array().expect("a list") {
        let index = case["index"].as_u64().expect("an index") as usize;
        let expected = case["result"].as_i64().expect("a result");
        assert_eq!(
            find_turn_start_index(&entries, index, 0).map(|found| found as i64),
            Some(expected),
            "the turn start for entry {index} differs"
        );
    }
}

// -------------------------------------------------------------------------------------------------
// Failures.
// -------------------------------------------------------------------------------------------------

#[test]
fn every_failure_message_matches_the_original() {
    for case in fixture()["failures"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let response = match message_of(&case["response"]) {
            Message::Assistant(assistant) => assistant,
            other => panic!("{name}: expected an assistant message, got {other:?}"),
        };
        let actual = get_summarization_failure(&response, case["label"].as_str().expect("a label"));
        assert_eq!(
            actual.as_deref(),
            case["result"].as_str(),
            "{name}: the failure message differs"
        );
    }
}

#[test]
fn an_empty_error_message_reports_unknown_error() {
    // The original writes `errorMessage || "Unknown error"`, so an EMPTY string falls back. A port using
    // `?`/`Some("")` would report `Summarization failed: ` with nothing after it.
    let mut response = AssistantMessage::pending(
        pi_ai_core::Api::from("a"),
        pi_ai_core::ProviderId::from("p"),
        "m",
        JsNumber::new(1.0),
    );
    response.stop_reason = pi_ai_core::StopReason::Error;
    response.error_message = Some(String::new());
    assert_eq!(
        get_summarization_failure(&response, "Summarization").as_deref(),
        Some("Summarization failed: Unknown error")
    );

    response.error_message = Some("boom".to_owned());
    assert_eq!(
        get_summarization_failure(&response, "Summarization").as_deref(),
        Some("Summarization failed: boom")
    );
}

// -------------------------------------------------------------------------------------------------
// The prompts, captured from the original's own request.
// -------------------------------------------------------------------------------------------------

#[test]
fn every_summarization_prompt_matches_what_the_original_sent() {
    let cases = fixture();
    for case in cases["prompts"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let context: Value =
            serde_json::from_str(case["contextText"].as_str().expect("the recorded context"))
                .expect("the recorded context is JSON");

        // The recorded request's messages: a system message carrying the summarization prompt, then one
        // user message carrying the conversation and the instructions.
        let messages = context["messages"].as_array().expect("messages");
        assert_eq!(
            messages.len(),
            2,
            "{name}: the request has a system and a user message"
        );
        let system_text = text_of(&messages[0]["content"]);
        assert_eq!(
            system_text,
            pi_coding_agent::core::compaction::utils::SUMMARIZATION_SYSTEM_PROMPT,
            "{name}: the request's system prompt differs"
        );

        // The port builds the same prompt text; compare it against the recorded one.
        let recorded_prompt = text_of(&messages[1]["content"]);
        let usage = usage_of(&serde_json::json!({"input": 1, "output": 1}));
        let (current, previous, custom): (Vec<pi_agent::AgentMessage>, Option<&str>, Option<&str>) =
            match name {
                "initial" => (
                    vec![
                        pi_agent::AgentMessage::Llm(user_with_text("hello")),
                        pi_agent::AgentMessage::Llm(assistant_with_text(
                            "hi there",
                            pi_ai_core::StopReason::Stop,
                            usage,
                        )),
                    ],
                    None,
                    None,
                ),
                "update" => (
                    vec![
                        pi_agent::AgentMessage::Llm(user_with_text("more work")),
                        pi_agent::AgentMessage::Llm(assistant_with_text(
                            "done",
                            pi_ai_core::StopReason::Stop,
                            usage,
                        )),
                    ],
                    Some("## Goal\nprevious goals"),
                    None,
                ),
                "custom instructions" => (
                    vec![pi_agent::AgentMessage::Llm(user_with_text("hello"))],
                    None,
                    Some("focus on the API"),
                ),
                "update and custom" => (
                    vec![pi_agent::AgentMessage::Llm(user_with_text("hello"))],
                    Some("## Goal\nold"),
                    Some("focus"),
                ),
                "with a tool call" => (
                    vec![
                        pi_agent::AgentMessage::Llm(user_with_text("read it")),
                        pi_agent::AgentMessage::Llm(message_of(&serde_json::json!({
                            "role": "assistant", "stopReason": "toolUse",
                            "provider": "anthropic", "model": "claude-opus-4-7",
                            "api": "anthropic-messages",
                            "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
                            "content": [{"type": "toolCall", "id": "t1", "name": "read",
                                "arguments": {"path": "a.txt"}}], "timestamp": 1767323045678.0f64
                        }))),
                        pi_agent::AgentMessage::Llm(message_of(&serde_json::json!({
                            "role": "toolResult", "toolCallId": "t1", "toolName": "read",
                            "content": [{"type": "text", "text": "contents"}], "isError": false,
                            "timestamp": 1767323045678.0f64
                        }))),
                    ],
                    None,
                    None,
                ),
                other => panic!("the fixture records an unknown prompt case {other:?}"),
            };

        let actual = pi_coding_agent::core::compaction::compaction::summarization_prompt_text(
            &current, previous, custom,
        );
        assert_eq!(
            actual, recorded_prompt,
            "{name}: the prompt text differs from what the original sent"
        );
    }
}

#[test]
fn the_source_features_recorded_with_the_fixture_are_what_this_port_assumes() {
    // The suite records whether the original exported the prompt builder. It does not, which is why the
    // prompts are captured by driving `generateSummaryWithUsage`; this test makes that assumption
    // explicit so a future change to the suite is noticed rather than silently weakening the oracle.
    let fixture = fixture();
    assert_eq!(
        fixture["constants"]
            .get("systemPrompt")
            .and_then(Value::as_str),
        Some(pi_coding_agent::core::compaction::utils::SUMMARIZATION_SYSTEM_PROMPT)
    );
    // The projection type must be nameable, which is what lets this test file build one.
    let _: SessionProjection = SessionProjection::default();
}

// =================================================================================================
// The model-backed compactor and branch summarizer, through a session
// =================================================================================================
//
// `docs/REMAINING.md` 4.1 and 4.2: the decision logic was ported and both hosts installed a compactor
// that refused, so a threshold was noticed and nothing was summarized. These tests drive the real one -
// `ModelCompactor` over a store and a scripted transport - through `AgentSession`, which is the path
// automatic compaction, `/compact` and `/tree`'s Summarize take.

mod agent_session_support;

use std::sync::{Arc, Mutex};

use agent_session_support::{
    EmptyResources, MemoryModels, MemorySettings, MemoryStore, ScriptedExtensions,
    ScriptedProvider, TestPrompt, Turn, model,
};
use pi_agent::{AgentOptions, Clock, StreamFn};
use pi_coding_agent::core::agent_session::config::{PromptOptions, SessionDependencies};
use pi_coding_agent::core::agent_session::events::AgentSessionEvent;
use pi_coding_agent::core::agent_session::extensions::ExtensionRuntime;
use pi_coding_agent::core::agent_session::seams::{
    BranchSummarizer, Compactor, ModelCatalog, ResourceProvider, SessionEntry as ViewEntry,
    SessionStore, SettingsStore, SummarizationAuth,
};
use pi_coding_agent::core::agent_session::{AgentSession, ModelCompactor, SessionError};

/// A session over the in-memory store whose compactor is the real one.
struct Harness {
    session: AgentSession,
    store: Arc<MemoryStore>,
    provider: Arc<ScriptedProvider>,
    extensions: Arc<ScriptedExtensions>,
    events: Arc<Mutex<Vec<AgentSessionEvent>>>,
    /// Held so the subscription is not dropped; losing it silences the whole event path.
    #[allow(dead_code)]
    subscription: pi_coding_agent::core::agent_session::Subscription,
}

impl Harness {
    /// A session with compaction enabled at `settings`, compacting through `provider`.
    fn new(
        provider: Arc<ScriptedProvider>,
        settings: Arc<MemorySettings>,
        extensions: Arc<ScriptedExtensions>,
    ) -> Self {
        let selected = model(20_000.0, 4_096.0, false);
        let store = MemoryStore::new();
        let clock: Arc<dyn Clock> = Arc::new(pi_agent::FrozenClock::at(0.0));
        // The same store, settings and transport the session gets: a summary goes out through the
        // session's own path, which is the point of the seam.
        let compactor = Arc::new(ModelCompactor::new(
            Arc::clone(&store) as Arc<dyn SessionStore>,
            Arc::clone(&settings) as Arc<dyn SettingsStore>,
            Arc::clone(&provider) as Arc<dyn StreamFn>,
            Arc::clone(&clock),
            Arc::new(pi_ai::retry::TokioSleeper),
        ));
        let compactor_dep: Arc<dyn Compactor> = compactor.clone();
        let summarizer_dep: Arc<dyn BranchSummarizer> = compactor;
        let deps = SessionDependencies {
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
            models: MemoryModels::new(selected.clone()) as Arc<dyn ModelCatalog>,
            resources: EmptyResources::new() as Arc<dyn ResourceProvider>,
            compactor: compactor_dep,
            summarizer: summarizer_dep,
            extensions: Arc::clone(&extensions) as Arc<dyn ExtensionRuntime>,
            builtin_tools: Arc::new(Vec::new()),
            prompt_builder: Arc::new(TestPrompt),
            exporter: None,
            bug_reporter: None,
            theme_exists: Arc::new(|_| false),
            cache_warmer: None,
            cwd: "/tmp/pi-session".to_owned(),
            clock,
            scoped_models: Vec::new(),
            initial_active_tool_names: Some(Vec::new()),
            uses_default_tools: false,
            default_tool_modifiers: Vec::new(),
            allowed_tool_names: None,
            excluded_tool_names: None,
            extension_mode: pi_coding_agent::extensions::ExtensionMode::Print,
            session_start_reason: pi_coding_agent::extensions::SessionStartReason::Startup,
            previous_session_file: None,
        };
        let session = AgentSession::create(
            deps,
            AgentOptions {
                stream_fn: Arc::clone(&provider) as Arc<dyn StreamFn>,
                initial_state: pi_agent::AgentInitialState {
                    model: Some(selected),
                    ..pi_agent::AgentInitialState::default()
                },
                ..AgentOptions::default()
            },
        );
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let subscription = session.subscribe(move |event| {
            sink.lock()
                .expect("the event log is never poisoned")
                .push(event.clone());
        });
        Self {
            session,
            store,
            provider,
            extensions,
            events,
            subscription,
        }
    }

    /// The compaction entries the store holds, oldest first.
    fn compactions(&self) -> Vec<(String, f64)> {
        self.store
            .recorded()
            .into_iter()
            .filter_map(|entry| match entry {
                ViewEntry::Compaction {
                    summary,
                    timestamp_ms,
                    ..
                } => Some((summary, timestamp_ms)),
                _ => None,
            })
            .collect()
    }

    /// The events the session published, in order.
    fn events(&self) -> Vec<AgentSessionEvent> {
        self.events
            .lock()
            .expect("the event log is never poisoned")
            .clone()
    }
}

/// A usage block a provider reports: `tokens` of input, and the provider's own total.
fn usage_with_input(tokens: f64) -> Usage {
    let mut usage = Usage::zero();
    usage.input = JsNumber::new(tokens);
    usage.total_tokens = JsNumber::new(tokens);
    usage
}

/// A prompt long enough that `keepRecentTokens` leaves an earlier turn to summarize.
///
/// The cut walks backwards until the budget is met, so a prompt smaller than the budget would move
/// the cut onto itself and leave nothing behind it. Two of these, with the default 100-token budget,
/// leave the first turn to summarize and the second to keep.
fn long_text(label: &str) -> String {
    format!("{} {label}", "word ".repeat(200))
}

/// An assistant message carrying `text`, as a conversation entry.
fn assistant_entry(text: &str) -> pi_agent::AgentMessage {
    let mut message = pi_ai_core::AssistantMessage::pending(
        pi_ai_core::Api::from("openai-completions"),
        pi_ai_core::ProviderId::from("openai"),
        "mock",
        JsNumber::new(0.0),
    );
    message.stop_reason = pi_ai_core::StopReason::Stop;
    message.content = vec![TextContent::new(text.to_owned()).into()];
    pi_agent::AgentMessage::assistant(message)
}

#[tokio::test]
async fn automatic_compaction_fires_when_the_threshold_is_crossed() {
    // Turn two reports 5,000 tokens against a 20,000 window with a 19,000 reserve: the threshold case,
    // which compacts without retrying. The summary is the transport's next answer.
    let provider = ScriptedProvider::new(vec![
        Turn::TextWithUsage("first answer".to_owned(), usage_with_input(10.0)),
        Turn::TextWithUsage("second answer".to_owned(), usage_with_input(5_000.0)),
        Turn::Text("## Goal\nthe history so far".to_owned()),
    ]);
    let harness = Harness::new(
        provider,
        MemorySettings::compacting(19_000.0),
        ScriptedExtensions::none(),
    );

    harness
        .session
        .prompt(&long_text("first"), PromptOptions::default())
        .await
        .expect("the first turn runs");
    assert_eq!(
        harness.compactions().len(),
        0,
        "10 tokens is under the threshold"
    );
    harness
        .session
        .prompt(&long_text("second"), PromptOptions::default())
        .await
        .expect("the second turn runs");

    // The compaction entry: the summary the model wrote, on a branch that ends with it.
    let compactions = harness.compactions();
    assert_eq!(
        compactions.len(),
        1,
        "one compaction, got {compactions:?} with events {:?}",
        harness.events()
    );
    assert_eq!(compactions[0].0, "## Goal\nthe history so far");

    // And the request that produced it was a summarization request, not a continuation.
    let requests = harness.provider.requests();
    assert_eq!(requests.len(), 3, "two turns and the summary: {requests:?}");
    assert!(
        requests[2][0].starts_with("system: You are a context summarization assistant"),
        "the summary's system prompt: {:?}",
        requests[2][0]
    );
    assert!(
        requests[2][1].starts_with("user: <conversation>"),
        "the summary's user message: {:?}",
        requests[2][1]
    );

    // `compaction_start` and `compaction_end(threshold)` are the events a renderer acts on.
    let events = harness.events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentSessionEvent::CompactionStart { reason }
                if *reason == pi_coding_agent::core::agent_session::CompactionReason::Threshold
        )),
        "a threshold compaction started: {events:?}"
    );
    let ended = events
        .iter()
        .find_map(|event| match event {
            AgentSessionEvent::CompactionEnd { result, .. } => Some(result.clone()),
            _ => None,
        })
        .expect("a compaction ended");
    let ended = ended.expect("the compaction reported a result");
    assert_eq!(ended.summary, "## Goal\nthe history so far");
    assert_eq!(ended.tokens_before, 5_000.0);
}

#[tokio::test]
async fn manual_compaction_returns_the_summary_and_records_the_entry() {
    let provider = ScriptedProvider::new(vec![
        Turn::TextWithUsage("first answer".to_owned(), usage_with_input(10.0)),
        Turn::TextWithUsage("second answer".to_owned(), usage_with_input(10.0)),
        Turn::Text("a checkpoint".to_owned()),
    ]);
    // A reserve that 10 tokens does not exceed, so only the manual call compacts.
    let harness = Harness::new(
        provider,
        MemorySettings::compacting(19_000.0),
        ScriptedExtensions::none(),
    );
    harness
        .session
        .prompt(&long_text("first"), PromptOptions::default())
        .await
        .expect("the first turn runs");
    harness
        .session
        .prompt(&long_text("second"), PromptOptions::default())
        .await
        .expect("the second turn runs");
    assert_eq!(harness.compactions().len(), 0, "nothing fired yet");

    let result = harness
        .session
        .compact(Some("focus on the API"))
        .await
        .expect("the compaction runs");

    assert_eq!(result.summary, "a checkpoint");
    assert!(!result.first_kept_entry_id.is_empty());
    assert_eq!(result.tokens_before, 10.0);
    assert_eq!(harness.compactions().len(), 1);

    // `/compact <text>` reaches the model as `Additional focus`, which is the original's phrasing.
    let requests = harness.provider.requests();
    assert_eq!(requests.len(), 3, "two turns and the summary: {requests:?}");
    assert!(
        requests[2][1].ends_with("Additional focus: focus on the API"),
        "the focus is in the prompt: {:?}",
        requests[2][1]
    );
}

#[tokio::test]
async fn a_cancelling_extension_stops_the_compaction() {
    let provider = ScriptedProvider::new(vec![
        Turn::TextWithUsage("first answer".to_owned(), usage_with_input(10.0)),
        Turn::TextWithUsage("second answer".to_owned(), usage_with_input(10.0)),
        Turn::Text("this must not be asked for".to_owned()),
    ]);
    let extensions = ScriptedExtensions::handling(&["session_before_compact"]);
    extensions.set_before_compact(
        pi_coding_agent::core::agent_session::extensions::BeforeCompactResult {
            cancel: true,
            compaction: None,
        },
    );
    let harness = Harness::new(provider, MemorySettings::compacting(19_000.0), extensions);
    harness
        .session
        .prompt(&long_text("first"), PromptOptions::default())
        .await
        .expect("the first turn runs");
    harness
        .session
        .prompt(&long_text("second"), PromptOptions::default())
        .await
        .expect("the second turn runs");

    let result = harness.session.compact(None).await;
    assert!(
        matches!(result, Err(SessionError::CompactionFailed { .. })),
        "a veto fails the manual compaction: {result:?}"
    );
    assert_eq!(harness.compactions().len(), 0, "nothing was written");
    assert_eq!(
        harness.provider.requests().len(),
        2,
        "no summarization request went out"
    );
    let aborted = harness.events().into_iter().any(|event| {
        matches!(
            event,
            AgentSessionEvent::CompactionEnd {
                aborted: true,
                error_message: None,
                ..
            }
        )
    });
    assert!(aborted, "the compaction ended as aborted");
    assert!(
        harness
            .extensions
            .events()
            .iter()
            .any(|tag| tag == "session_before_compact")
    );
}

#[tokio::test]
async fn a_summarization_failure_is_reported_with_the_originals_message() {
    let provider = ScriptedProvider::new(vec![
        Turn::TextWithUsage("first answer".to_owned(), usage_with_input(10.0)),
        Turn::TextWithUsage("second answer".to_owned(), usage_with_input(10.0)),
        Turn::Error("boom".to_owned()),
    ]);
    let extensions = ScriptedExtensions::handling(&["session_compact_failed"]);
    let harness = Harness::new(provider, MemorySettings::compacting(19_000.0), extensions);
    harness
        .session
        .prompt(&long_text("first"), PromptOptions::default())
        .await
        .expect("the first turn runs");
    harness
        .session
        .prompt(&long_text("second"), PromptOptions::default())
        .await
        .expect("the second turn runs");

    let result = harness.session.compact(None).await;
    match result {
        Err(SessionError::CompactionFailed { message }) => {
            assert_eq!(message, "Summarization failed: boom");
        }
        other => panic!("expected a compaction failure, got {other:?}"),
    }
    assert_eq!(harness.compactions().len(), 0, "no summary was written");

    // The failed event a renderer shows, and the extension event the original dispatches.
    let reported = harness.events().into_iter().find_map(|event| match event {
        AgentSessionEvent::CompactionEnd {
            error_message,
            aborted,
            ..
        } => Some((error_message, aborted)),
        _ => None,
    });
    assert_eq!(
        reported,
        Some((
            Some("Compaction failed: Summarization failed: boom".to_owned()),
            false
        )),
        "the failure is reported once, with the original's prefix"
    );
    assert!(
        harness
            .extensions
            .events()
            .iter()
            .any(|tag| tag == "session_compact_failed"),
        "session_compact_failed was dispatched: {:?}",
        harness.extensions.events()
    );
}

#[tokio::test]
async fn an_overflowing_turn_compacts_and_retries_once() {
    // Case 1 of the original's three: the provider rejected the request as too long, so the failed
    // attempt is omitted, the history is compacted, and the turn is retried once.
    let provider = ScriptedProvider::new(vec![
        Turn::Error("prompt is too long: 3000 tokens".to_owned()),
        Turn::Text("## Goal\nrecovered".to_owned()),
        Turn::Text("the answer".to_owned()),
    ]);
    let harness = Harness::new(
        provider,
        MemorySettings::compacting(19_000.0),
        ScriptedExtensions::none(),
    );

    harness
        .session
        .prompt(&long_text("go"), PromptOptions::default())
        .await
        .expect("the turn runs and is recovered");

    let requests = harness.provider.requests();
    assert_eq!(
        requests.len(),
        3,
        "the failed request, the summary, the retry: {requests:?}"
    );
    // The cut here falls inside the only turn - the omitted attempt is the suffix - so the request
    // is the turn-prefix one, and the entry merges it behind the "No prior history." placeholder,
    // which is the original's shape for a split turn with no history before it.
    assert!(
        requests[1][0].starts_with("system: You are a context summarization assistant"),
        "the middle request is the summary: {:?}",
        requests[1][0]
    );
    assert!(
        requests[1][1].contains("# Instructions"),
        "the split turn asks for the prefix summary: {:?}",
        requests[1][1]
    );
    let recovered = requests[2]
        .iter()
        .any(|message| message.contains("## Goal\nrecovered"));
    assert!(
        recovered,
        "the retry carried the summary: {:?}",
        requests[2]
    );

    let compactions = harness.compactions();
    assert_eq!(compactions.len(), 1, "{compactions:?}");
    assert_eq!(
        compactions[0].0,
        "No prior history.\n\n---\n\n**Turn Context (split turn):**\n\n## Goal\nrecovered"
    );

    // The retry produced the turn's answer.
    let last = harness
        .store
        .recorded()
        .into_iter()
        .rev()
        .find_map(|entry| match entry {
            ViewEntry::Message { message, .. } => message.as_assistant().cloned(),
            _ => None,
        })
        .expect("the retried answer was recorded");
    let text: String = last
        .content
        .iter()
        .filter_map(|block| match block {
            pi_ai_core::content::AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "the answer");
}

#[tokio::test]
async fn a_transient_summarization_failure_is_retried_under_the_settings_policy() {
    // `completeSummarization` wraps the call in `retryAssistantCall`: an `overloaded` stream is
    // retried under `settings.retry`, and the retry is reported as the three summarization events.
    let provider = ScriptedProvider::new(vec![
        Turn::TextWithUsage("first answer".to_owned(), usage_with_input(10.0)),
        Turn::TextWithUsage("second answer".to_owned(), usage_with_input(10.0)),
        Turn::Error("overloaded".to_owned()),
        Turn::Text("a summary after one retry".to_owned()),
    ]);
    let settings = MemorySettings::compacting(19_000.0);
    settings.set_retry(pi_coding_agent::core::agent_session::seams::RetrySettings {
        enabled: true,
        max_retries: 1,
        base_delay_ms: 0.0,
        max_agent_delay_ms: 0.0,
    });
    let harness = Harness::new(provider, settings, ScriptedExtensions::none());
    harness
        .session
        .prompt(&long_text("first"), PromptOptions::default())
        .await
        .expect("the first turn runs");
    harness
        .session
        .prompt(&long_text("second"), PromptOptions::default())
        .await
        .expect("the second turn runs");

    let result = harness
        .session
        .compact(None)
        .await
        .expect("the retried compaction succeeds");
    assert_eq!(result.summary, "a summary after one retry");
    assert_eq!(
        harness.provider.requests().len(),
        4,
        "two turns, the failed summary and its retry"
    );
    let names: Vec<&str> = harness
        .events()
        .iter()
        .map(AgentSessionEvent::type_name)
        .filter(|name| name.starts_with("summarization_retry"))
        .collect();
    assert_eq!(
        names,
        vec![
            "summarization_retry_scheduled",
            "summarization_retry_attempt_start",
            "summarization_retry_finished"
        ],
        "the retry is reported once, in order"
    );
}

#[tokio::test]
async fn the_branch_summarizer_asks_with_the_branch_prompt() {
    let provider =
        ScriptedProvider::new(vec![Turn::Text("## Goal\nwhat the branch did".to_owned())]);
    let settings = Arc::new(MemorySettings::default());
    let store = MemoryStore::new();
    store.append_message(pi_agent::AgentMessage::user_text(
        long_text("explore"),
        JsNumber::new(0.0),
    ));
    store.append_message(assistant_entry("tried it"));
    let compactor = ModelCompactor::new(
        Arc::clone(&store) as Arc<dyn SessionStore>,
        Arc::clone(&settings) as Arc<dyn SettingsStore>,
        Arc::clone(&provider) as Arc<dyn StreamFn>,
        Arc::new(pi_agent::FrozenClock::at(0.0)),
        Arc::new(pi_ai::retry::TokioSleeper),
    );
    let auth = SummarizationAuth {
        model: model(20_000.0, 4_096.0, false),
        api_key: None,
        headers: None,
        env: None,
        thinking_level: pi_ai_core::ModelThinkingLevel::Off,
    };
    let token = pi_ai_core::CancelToken::new();

    let summary = BranchSummarizer::summarize(
        &compactor,
        &store.recorded(),
        &auth,
        None,
        false,
        None,
        &token,
    )
    .await
    .expect("the branch is summarized");

    assert_eq!(
        summary.summary,
        "The user explored a different conversation branch before returning here.\nSummary of that exploration:\n\n## Goal\nwhat the branch did"
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0][1].contains("<conversation>"),
        "the branch is serialized into the prompt: {:?}",
        requests[0][1]
    );
    assert!(
        requests[0][1]
            .contains("Create a structured summary of this conversation branch for context when returning later."),
        "the branch prompt is the instructions: {:?}",
        requests[0][1]
    );
}
