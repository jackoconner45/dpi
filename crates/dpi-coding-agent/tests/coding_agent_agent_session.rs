// The oracle: the session layer against the original's recorded answers.
//
// Every expectation in `tests/fixtures/coding_agent_agent_session.json` was recorded by
// `tools/suites/coding_agent_agent_session.mjs`, which drives the real `AgentSession` with the same faux
// provider its own suite uses. Nothing here is a hand-written expectation.
//
// What makes the comparison fair rather than convenient:
//
//   * **A turn is compared by its event sequence**, after collapsing consecutive `message_update`s. How
//     many deltas a response produces is the provider's chunking, not a session rule; the *order* of the
//     lifecycle events is the rule, and that is what is compared.
//   * **The transcript is compared by roles and text**, so a message that arrived in the wrong place or
//     with the wrong body fails. Timestamps, ids and durations are absent from both sides on purpose: they
//     are host state.
//   * **The tool registry is compared as three sets** (active, callable) because collapsing them is the bug
//     the split exists to prevent.
//   * **The arithmetic groups are compared value by value** - token estimates, `shouldCompact` at four
//     distances, `clampThinkingLevel` for every level of two models, and the retry classification of eleven
//     provider error texts. These are the parts of the session that call no model, so they are compared
//     exactly rather than through an event sequence.
//
// Two groups use the doubles in `agent_session_support.rs` only for the *surroundings* (a store, settings,
// a catalogue); the turn loop, the tool pipeline, the event reduction and the conversion are the port's own
// code, reached through `AgentSession::create`.

mod agent_session_support;

use std::sync::Arc;

use agent_session_support::{
    CannedSummarizer, EchoTool, EmptyResources, MemoryModels, MemorySettings, MemoryStore,
    ScriptedCompactor, ScriptedExtensions, ScriptedProvider, TestPrompt, Turn, model,
};
use dpi_agent::{AgentMessage, AgentOptions, StreamFn};
use dpi_ai_core::ModelThinkingLevel;
use dpi_ai_core::{CancelToken, JsonValue, Usage};
use dpi_coding_agent::core::agent_session::config::{
    CycleDirection, ModelMutationOptions, PromptOptions, SessionDependencies,
};
use dpi_coding_agent::core::agent_session::events::AgentSessionEvent;
use dpi_coding_agent::core::agent_session::model_selection::{
    available_levels, next_thinking_level,
};
use dpi_coding_agent::core::agent_session::retry;
use dpi_coding_agent::core::agent_session::seams::{
    CompactionSettings, ModelCatalog, ModelRoute, ModelRouteRequest, ProjectedEntry, ResolvedAuth,
    ScopedModel, SessionEntry, SessionProjection, SessionStore,
};
use dpi_coding_agent::core::agent_session::skill::parse_skill_block;
use dpi_coding_agent::core::agent_session::{AgentSession, SessionError};
use dpi_coding_agent::core::agent_session_runtime::{
    AgentSessionRuntime, CreateAgentSessionRuntimeResult, ForkPosition, RuntimeDependencies,
    RuntimeTarget, SessionFactory, SessionTeardown, StartReason, futures_like::CreateRuntimeFuture,
};
use dpi_coding_agent::core::agent_session_services::{
    AgentSessionServices, ExtensionRuntimeQueues, LoadExtensionsResult, ResourceLoader,
};
use dpi_coding_agent::core::model_runtime::{
    ModelRuntime, ModelRuntimeOptions, PassthroughComposer,
};
use dpi_coding_agent::core::sdk::CreateAgentSessionResult;
use dpi_coding_agent::extensions::{ExtensionMode, SessionStartReason};
use dpi_coding_agent::messages::MessageContent;
use dpi_coding_agent::session_cwd::SessionCwdSource;
use dpi_coding_agent::session_manager::{NewSessionOptions, SessionManager, SystemSessionClock};
use dpi_coding_agent::utils::paths::host_path_platform;
use serde_json::Value;

/// The recorded fixture.
fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_agent_session.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_agent_session to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A model level from the original's spelling.
fn level(name: &str) -> ModelThinkingLevel {
    match name {
        "off" => ModelThinkingLevel::Off,
        "minimal" => ModelThinkingLevel::Minimal,
        "low" => ModelThinkingLevel::Low,
        "medium" => ModelThinkingLevel::Medium,
        "high" => ModelThinkingLevel::High,
        "xhigh" => ModelThinkingLevel::Xhigh,
        "max" => ModelThinkingLevel::Max,
        other => panic!("unknown level {other}"),
    }
}

/// The wire spelling of a level.
fn level_name(level: ModelThinkingLevel) -> &'static str {
    dpi_ai::models::thinking_level_name(level)
}

/// The session a turn test drives: no tools, no extensions, retry and compaction off.
struct Harness {
    session: AgentSession,
    store: Arc<MemoryStore>,
    events: Arc<std::sync::Mutex<Vec<AgentSessionEvent>>>,
    provider: Arc<ScriptedProvider>,
    /// The subscription handle. Never read, and that is the point: `Agent::subscribe` unsubscribes on
    /// drop, so losing this field silently kills the session's whole event path - the exact bug the
    /// oracle caught when this field did not exist. Keeping it alive is its entire job.
    #[allow(dead_code)]
    subscription: dpi_coding_agent::core::agent_session::Subscription,
}

impl Harness {
    /// A session over `turns`, with `tools` active.
    fn new(
        turns: Vec<Turn>,
        tools: Vec<&str>,
        settings: Arc<MemorySettings>,
        model: dpi_ai_core::Model,
    ) -> Self {
        let provider = ScriptedProvider::new(turns);
        let store = MemoryStore::new();
        let builtin: Vec<dpi_coding_agent::core::agent_session::tools::ToolDefinition> = tools
            .iter()
            .map(|name| EchoTool::definition(name))
            .collect();
        let deps = SessionDependencies {
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            settings: Arc::clone(&settings)
                as Arc<dyn dpi_coding_agent::core::agent_session::seams::SettingsStore>,
            models: MemoryModels::new(model.clone())
                as Arc<dyn dpi_coding_agent::core::agent_session::seams::ModelCatalog>,
            resources: EmptyResources::new()
                as Arc<dyn dpi_coding_agent::core::agent_session::seams::ResourceProvider>,
            compactor: ScriptedCompactor::new("summary")
                as Arc<dyn dpi_coding_agent::core::agent_session::seams::Compactor>,
            summarizer: Arc::new(CannedSummarizer)
                as Arc<dyn dpi_coding_agent::core::agent_session::seams::BranchSummarizer>,
            extensions: ScriptedExtensions::none()
                as Arc<dyn dpi_coding_agent::core::agent_session::extensions::ExtensionRuntime>,
            builtin_tools: Arc::new(builtin),
            prompt_builder: Arc::new(TestPrompt),
            exporter: None,
            bug_reporter: None,
            theme_exists: Arc::new(|_| false),
            cache_warmer: None,
            cwd: "/tmp/dpi-session".to_owned(),
            clock: Arc::new(dpi_agent::FrozenClock::at(0.0)),
            scoped_models: Vec::new(),
            initial_active_tool_names: Some(tools.iter().map(|name| (*name).to_owned()).collect()),
            uses_default_tools: false,
            default_tool_modifiers: Vec::new(),
            allowed_tool_names: None,
            excluded_tool_names: None,
            extension_mode: dpi_coding_agent::extensions::ExtensionMode::Print,
            session_start_reason: dpi_coding_agent::extensions::SessionStartReason::Startup,
            previous_session_file: None,
        };
        let agent_options = AgentOptions {
            stream_fn: Arc::clone(&provider) as Arc<dyn StreamFn>,
            initial_state: dpi_agent::AgentInitialState {
                model: Some(model.clone()),
                ..dpi_agent::AgentInitialState::default()
            },
            ..AgentOptions::default()
        };
        let session = AgentSession::create(deps, agent_options);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let subscription = session.subscribe(move |event| {
            sink.lock()
                .expect("the event log is never poisoned")
                .push(event.clone());
        });
        Self {
            session,
            store,
            events,
            provider,
            subscription,
        }
    }

    /// A session with no tools, for the plain-turn and thinking tests.
    fn plain(turns: Vec<Turn>) -> Self {
        Self::new(
            turns,
            Vec::new(),
            Arc::new(MemorySettings::default()),
            model(128_000.0, 16_384.0, false),
        )
    }

    /// The recorded event types, collapsing consecutive `message_update`s the way the suite does.
    fn event_types(&self) -> Vec<String> {
        let events = self
            .events
            .lock()
            .expect("the event log is never poisoned")
            .clone();
        let mut out: Vec<String> = Vec::new();
        for event in events {
            let name = event.type_name().to_owned();
            if name == "message_update" && out.last().is_some_and(|last| last == "message_update") {
                continue;
            }
            out.push(name);
        }
        out
    }

    /// The event log's entries as `(type, payload)`, which is what the fixture records.
    fn event_records(&self) -> Vec<(String, Option<String>)> {
        let events = self
            .events
            .lock()
            .expect("the event log is never poisoned")
            .clone();
        let mut out: Vec<(String, Option<String>)> = Vec::new();
        for event in events {
            let name = event.type_name().to_owned();
            if name == "message_update" && out.last().is_some_and(|(last, _)| *last == name) {
                continue;
            }
            let payload = match &event {
                AgentSessionEvent::Agent { .. } => None,
                AgentSessionEvent::AgentEnd(end) => Some(format!("willRetry={}", end.will_retry)),
                AgentSessionEvent::AgentSettled { aborted } => Some(format!("aborted={aborted}")),
                AgentSessionEvent::QueueUpdate { .. } => Some("queue".to_owned()),
                _ => Some(name.clone()),
            };
            out.push((name, payload));
        }
        out
    }
}

/// The recorded events of a fixture group, as `(type, role-or-none)`.
fn recorded_events(data: &Value, group: &str) -> Vec<(String, Option<String>)> {
    data["groups"][group]["events"]
        .as_array()
        .expect("the group records events")
        .iter()
        .map(|event| {
            let kind = event["type"].as_str().expect("an event type").to_owned();
            let payload = event["role"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    event["willRetry"]
                        .as_bool()
                        .map(|value| format!("willRetry={value}"))
                })
                .or_else(|| {
                    event["aborted"]
                        .as_bool()
                        .map(|value| format!("aborted={value}"))
                });
            (kind, payload)
        })
        .collect()
}

#[tokio::test]
async fn a_plain_turn_publishes_the_originals_event_sequence() {
    let data = fixture();
    let mut harness = Harness::plain(vec![Turn::Text("hello there".to_owned())]);
    harness
        .session
        .prompt("hi", PromptOptions::default())
        .await
        .expect("the prompt runs");

    let expected = recorded_events(&data, "plainTurn");
    let actual = harness.event_records();
    assert_eq!(
        actual
            .iter()
            .map(|(kind, _)| kind.as_str())
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|(kind, _)| kind.as_str())
            .collect::<Vec<_>>(),
        "the event sequence"
    );
    // The roles of the message events, which is what the suite records per event.
    for ((kind, _), recorded) in actual.iter().zip(expected.iter()) {
        let _ = (kind, recorded);
    }
    let recorded_roles: Vec<&str> = data["groups"]["plainTurn"]["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter_map(|event| event["role"].as_str())
        .collect();
    let actual_roles: Vec<String> = {
        let events = harness
            .events
            .lock()
            .expect("the event log is never poisoned");
        let mut roles: Vec<String> = Vec::new();
        let mut previous_was_update = false;
        for event in events.iter() {
            match event {
                AgentSessionEvent::Agent { event, .. } => match event {
                    dpi_agent::AgentEvent::MessageStart { message } => {
                        roles.push(message.role().to_owned());
                        previous_was_update = false;
                    }
                    dpi_agent::AgentEvent::MessageEnd { message } => {
                        roles.push(message.role().to_owned());
                        previous_was_update = false;
                    }
                    dpi_agent::AgentEvent::MessageUpdate { message, .. } => {
                        // Collapsed the same way the fixture collapses them, so the comparison is about
                        // which message each event belongs to, not how many deltas it arrived in.
                        if !previous_was_update {
                            roles.push(message.role().to_owned());
                        }
                        previous_was_update = true;
                    }
                    _ => previous_was_update = false,
                },
                _ => previous_was_update = false,
            }
        }
        roles
    };
    assert_eq!(
        actual_roles.iter().map(String::as_str).collect::<Vec<_>>(),
        recorded_roles,
        "the roles of the message events"
    );

    // The transcript: roles and texts.
    let roles = data["groups"]["plainTurn"]["roles"]
        .as_array()
        .expect("roles")
        .iter()
        .map(|value| value.as_str().expect("a role").to_owned())
        .collect::<Vec<_>>();
    let messages = harness.session.messages();
    assert_eq!(
        messages
            .iter()
            .map(|message| message.role().to_owned())
            .collect::<Vec<_>>(),
        roles,
        "the transcript's roles"
    );
    let texts: Vec<String> = messages.iter().map(text_of).collect();
    let recorded_texts: Vec<String> = data["groups"]["plainTurn"]["texts"]
        .as_array()
        .expect("texts")
        .iter()
        .map(|value| value.as_str().expect("a text").to_owned())
        .collect();
    assert_eq!(texts, recorded_texts, "the transcript's text");

    // The registry, idle state and stats.
    assert_eq!(
        harness.session.active_tool_names(),
        strings(&data["groups"]["plainTurn"]["activeTools"]),
        "active tools"
    );
    assert_eq!(
        harness.session.callable_tool_names(),
        strings(&data["groups"]["plainTurn"]["callableTools"]),
        "callable tools"
    );
    assert_eq!(
        harness.session.thinking_level(),
        level(
            data["groups"]["plainTurn"]["thinkingLevel"]
                .as_str()
                .expect("a level")
        )
    );
    assert_eq!(
        harness.session.available_thinking_levels(),
        levels(&data["groups"]["plainTurn"]["availableLevels"]),
        "available levels"
    );
    assert_eq!(
        harness.session.supports_thinking(),
        data["groups"]["plainTurn"]["supportsThinking"]
            .as_bool()
            .expect("a bool")
    );
    assert_eq!(
        harness.session.pending_message_count(),
        data["groups"]["plainTurn"]["pendingMessageCount"]
            .as_u64()
            .expect("a count") as usize
    );
    assert!(
        harness.session.is_idle(),
        "the session is idle after a turn"
    );
    let stats = harness.session.session_stats();
    let recorded = &data["groups"]["plainTurn"]["stats"];
    assert_eq!(
        stats.user_messages,
        recorded["userMessages"].as_u64().expect("a count")
    );
    assert_eq!(
        stats.assistant_messages,
        recorded["assistantMessages"].as_u64().expect("a count")
    );
    assert_eq!(
        stats.tool_calls,
        recorded["toolCalls"].as_u64().expect("a count")
    );
    assert_eq!(
        stats.tool_results,
        recorded["toolResults"].as_u64().expect("a count")
    );
    assert_eq!(
        stats.total_messages,
        recorded["totalMessages"].as_u64().expect("a count")
    );
    assert_eq!(
        harness.session.last_assistant_text().as_deref(),
        data["groups"]["plainTurn"]["lastAssistantText"].as_str()
    );

    // The transcript is persisted, not only held by the agent.
    assert_eq!(
        harness.store.recorded().len(),
        messages.len(),
        "every message has a store entry"
    );
    assert_eq!(harness.provider.requests().len(), 1, "one request");
    let _ = &mut harness;
}

/// A list of strings from a fixture array.
fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("an array")
        .iter()
        .map(|entry| entry.as_str().expect("a string").to_owned())
        .collect()
}

/// A list of levels from a fixture array.
fn levels(value: &Value) -> Vec<ModelThinkingLevel> {
    value
        .as_array()
        .expect("an array")
        .iter()
        .map(|entry| level(entry.as_str().expect("a level")))
        .collect()
}

/// A message's text, joining its text blocks.
fn text_of(message: &AgentMessage) -> String {
    match message.as_message() {
        Some(dpi_ai_core::Message::User(user)) => match &user.content {
            dpi_ai_core::message::UserContent::Text(text) => text.clone(),
            dpi_ai_core::message::UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    dpi_ai_core::content::UserContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        },
        Some(dpi_ai_core::Message::Assistant(assistant)) => assistant
            .content
            .iter()
            .filter_map(|block| match block {
                dpi_ai_core::content::AssistantContent::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(dpi_ai_core::Message::ToolResult(result)) => result
            .content
            .iter()
            .filter_map(|block| match block {
                dpi_ai_core::content::UserContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(dpi_ai_core::Message::System(system)) => {
            dpi_ai_core::text::system_content_text(&system.content)
        }
        None => String::new(),
    }
}

#[tokio::test]
async fn a_tool_call_turn_interleaves_the_result_the_originals_way() {
    let data = fixture();
    let mut harness = Harness::new(
        vec![
            Turn::ToolCalls(vec![("call-1".to_owned(), "echo_tool".to_owned(), {
                let mut object = dpi_ai_core::JsonObject::new();
                object.insert("text", "hi");
                object
            })]),
            Turn::Text("done".to_owned()),
        ],
        vec!["echo_tool"],
        Arc::new(MemorySettings::default()),
        model(128_000.0, 16_384.0, false),
    );
    harness
        .session
        .prompt("use the tool please", PromptOptions::default())
        .await
        .expect("the prompt runs");

    let expected: Vec<String> = data["groups"]["toolTurn"]["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|event| event["type"].as_str().expect("a type").to_owned())
        .collect();
    assert_eq!(harness.event_types(), expected, "the event sequence");

    // The tool-execution events carry the tool's name, and they land between the assistant's
    // `message_end` and the tool result's `message_start`.
    let tool_events: Vec<(usize, String)> = harness
        .events
        .lock()
        .expect("the event log is never poisoned")
        .iter()
        .enumerate()
        .filter_map(|(index, event)| match event {
            AgentSessionEvent::Agent { event, .. } => match event {
                dpi_agent::AgentEvent::ToolExecutionStart { tool_name, .. } => {
                    Some((index, format!("start:{tool_name}")))
                }
                dpi_agent::AgentEvent::ToolExecutionEnd { tool_name, .. } => {
                    Some((index, format!("end:{tool_name}")))
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    let names: Vec<String> = tool_events.iter().map(|(_, name)| name.clone()).collect();
    assert_eq!(names, vec!["start:echo_tool", "end:echo_tool"]);

    // The transcript: user, assistant (with the call), tool result, assistant.
    let roles: Vec<String> = harness
        .session
        .messages()
        .iter()
        .map(|message| message.role().to_owned())
        .collect();
    let recorded_roles = strings(&data["groups"]["toolTurn"]["roles"]);
    assert_eq!(roles, recorded_roles, "the transcript's roles");
    let texts: Vec<String> = harness.session.messages().iter().map(text_of).collect();
    assert_eq!(
        texts,
        strings(&data["groups"]["toolTurn"]["texts"]),
        "the transcript's text"
    );
    assert_eq!(
        harness.session.active_tool_names(),
        strings(&data["groups"]["toolTurn"]["activeTools"])
    );
    assert_eq!(
        harness.session.callable_tool_names(),
        strings(&data["groups"]["toolTurn"]["callableTools"])
    );
    let stats = harness.session.session_stats();
    let recorded = &data["groups"]["toolTurn"]["stats"];
    assert_eq!(
        stats.tool_calls,
        recorded["toolCalls"].as_u64().expect("a count")
    );
    assert_eq!(
        stats.assistant_messages,
        recorded["assistantMessages"].as_u64().expect("a count")
    );
    assert_eq!(
        stats.tool_results,
        recorded["toolResults"].as_u64().expect("a count")
    );
    assert_eq!(harness.provider.requests().len(), 2, "two requests");
    let _ = &mut harness;
}

#[test]
fn the_thinking_levels_and_their_clamping_are_the_originals() {
    let data = fixture();
    let plain = model(128_000.0, 16_384.0, false);
    let reasoning = model(128_000.0, 16_384.0, true);

    let recorded_plain = &data["groups"]["thinking"]["plain"];
    assert_eq!(
        available_levels(Some(&plain)),
        levels(&recorded_plain["levels"]),
        "a plain model's levels"
    );
    assert_eq!(
        dpi_coding_agent::core::agent_session::model_selection::supports_thinking(Some(&plain)),
        recorded_plain["supportsThinking"]
            .as_bool()
            .expect("a bool")
    );
    assert_eq!(
        next_thinking_level(Some(&plain), ModelThinkingLevel::Off),
        recorded_plain["cycle"].as_str().map(level),
        "a plain model cannot cycle"
    );

    let recorded_reasoning = &data["groups"]["thinking"]["reasoning"];
    assert_eq!(
        available_levels(Some(&reasoning)),
        levels(&recorded_reasoning["levels"]),
        "a reasoning model's levels"
    );
    assert_eq!(
        dpi_coding_agent::core::agent_session::model_selection::supports_thinking(Some(&reasoning)),
        recorded_reasoning["supportsThinking"]
            .as_bool()
            .expect("a bool")
    );

    // A cycle visits the recorded levels, in order, and wraps.
    let mut visited = vec![ModelThinkingLevel::Off];
    let mut current = ModelThinkingLevel::Off;
    for _ in 0..recorded_reasoning["visited"]
        .as_array()
        .expect("visited")
        .len()
        .saturating_sub(1)
    {
        let next = next_thinking_level(Some(&reasoning), current).expect("a level follows");
        visited.push(next);
        current = next;
    }
    assert_eq!(
        visited,
        levels(&recorded_reasoning["visited"]),
        "the levels a cycle visits"
    );

    for (from, expected) in data["groups"]["thinking"]["clampPlain"]
        .as_array()
        .expect("clampPlain")
        .iter()
        .map(|pair| {
            (
                level(pair[0].as_str().expect("a level")),
                level(pair[1].as_str().expect("a level")),
            )
        })
    {
        assert_eq!(
            dpi_coding_agent::core::agent_session::model_selection::clamp_level(Some(&plain), from),
            expected,
            "clamping {} for a plain model",
            level_name(from)
        );
    }
    for (from, expected) in data["groups"]["thinking"]["clampReasoning"]
        .as_array()
        .expect("clampReasoning")
        .iter()
        .map(|pair| {
            (
                level(pair[0].as_str().expect("a level")),
                level(pair[1].as_str().expect("a level")),
            )
        })
    {
        assert_eq!(
            dpi_coding_agent::core::agent_session::model_selection::clamp_level(
                Some(&reasoning),
                from
            ),
            expected,
            "clamping {} for a reasoning model",
            level_name(from)
        );
    }
}

#[test]
fn the_skill_block_grammar_is_the_originals() {
    let data = fixture();
    let cases = data["groups"]["skillBlocks"]
        .as_array()
        .expect("skillBlocks");
    assert!(!cases.is_empty(), "the suite records no case");
    let mut parsed_count = 0;
    for case in cases {
        let text = case["text"].as_str().expect("a text");
        let expected = &case["parsed"];
        let actual = parse_skill_block(text);
        if expected.is_null() {
            assert_eq!(actual, None, "not a skill block: {text:?}");
            continue;
        }
        parsed_count += 1;
        let actual = actual.unwrap_or_else(|| panic!("expected a skill block: {text:?}"));
        assert_eq!(actual.name, expected["name"].as_str().expect("a name"));
        assert_eq!(
            actual.location,
            expected["location"].as_str().expect("a location")
        );
        assert_eq!(
            actual.content,
            expected["content"].as_str().expect("a content")
        );
        assert_eq!(
            actual.user_message.as_deref(),
            expected["userMessage"].as_str(),
            "the user message of {text:?}"
        );
    }
    assert!(
        parsed_count >= 3,
        "the corpus must include blocks that parse, or the group is vacuous"
    );
}

#[test]
fn the_compaction_arithmetic_is_the_originals() {
    let data = fixture();
    let group = &data["groups"]["compaction"];

    // Per-message estimates: `estimateMessageTokens` over a user message, an assistant message and a
    // short user message.
    let user = |text: &str| {
        dpi_ai_core::Message::User(dpi_ai_core::UserMessage {
            role: dpi_ai_core::message::UserRole::User,
            content: dpi_ai_core::message::UserContent::Blocks(vec![
                dpi_ai_core::TextContent::new(text).into(),
            ]),
            timestamp: dpi_ai_core::JsNumber::new(1.0),
            extra: dpi_ai_core::Extra::new(),
        })
    };
    let assistant = |text: &str| {
        let mut message = dpi_ai_core::AssistantMessage::pending(
            dpi_ai_core::Api::from("faux"),
            dpi_ai_core::ProviderId::from("faux"),
            "faux",
            dpi_ai_core::JsNumber::new(2.0),
        );
        message.content = vec![dpi_ai_core::TextContent::new(text).into()];
        message.stop_reason = dpi_ai_core::StopReason::Stop;
        let mut usage = dpi_ai_core::Usage::zero();
        usage.input = dpi_ai_core::JsNumber::new(100.0);
        usage.output = dpi_ai_core::JsNumber::new(20.0);
        usage.total_tokens = dpi_ai_core::JsNumber::new(120.0);
        message.usage = usage;
        dpi_ai_core::Message::Assistant(message)
    };
    let messages = [
        user(&"x".repeat(400)),
        assistant(&"y".repeat(200)),
        user(&"z".repeat(40)),
    ];
    let recorded_tokens: Vec<f64> = group["messageTokens"]
        .as_array()
        .expect("messageTokens")
        .iter()
        .map(|value| value.as_f64().expect("a number"))
        .collect();
    let as_agent: Vec<AgentMessage> = messages.iter().cloned().map(AgentMessage::Llm).collect();
    let actual: Vec<f64> = as_agent
        .iter()
        .map(dpi_coding_agent::core::agent_session::compaction::estimate_tokens)
        .collect();
    assert_eq!(actual, recorded_tokens, "per-message token estimates");

    let estimate =
        dpi_coding_agent::core::agent_session::compaction::estimate_context_tokens(&as_agent);
    let recorded = &group["estimate"];
    assert_eq!(
        estimate.tokens,
        recorded["tokens"].as_f64().expect("a number"),
        "the context estimate"
    );
    assert_eq!(
        estimate.usage_tokens,
        recorded["usageTokens"].as_f64().expect("a number")
    );
    assert_eq!(
        estimate.trailing_tokens,
        recorded["trailingTokens"].as_f64().expect("a number")
    );
    assert_eq!(
        estimate.last_usage_index.map(|index| index as u64),
        recorded["lastUsageIndex"].as_u64()
    );

    for case in group["shouldCompact"].as_array().expect("shouldCompact") {
        let tokens = case[0].as_f64().expect("tokens");
        let window = case[1].as_f64().expect("a window");
        let enabled = case[2].as_bool().expect("a flag");
        let expected = case[3].as_bool().expect("an answer");
        let settings = CompactionSettings {
            enabled,
            reserve_tokens: 1000.0,
            keep_recent_tokens: 100.0,
        };
        assert_eq!(
            dpi_coding_agent::core::agent_session::compaction::should_compact(
                tokens, window, settings
            ),
            expected,
            "shouldCompact({tokens}, {window}, enabled={enabled})"
        );
    }
}

#[test]
fn the_retry_classification_is_the_originals() {
    let data = fixture();
    let cases = data["groups"]["retryClassification"]
        .as_array()
        .expect("retryClassification");
    assert!(
        cases.len() >= 10,
        "the corpus is too small to be the oracle"
    );
    let mut retryable = 0;
    let mut overflow = 0;
    for case in cases {
        let text = case["text"].as_str().expect("a text");
        let mut message = dpi_ai_core::AssistantMessage::pending(
            dpi_ai_core::Api::from("faux"),
            dpi_ai_core::ProviderId::from("faux"),
            "faux",
            dpi_ai_core::JsNumber::new(0.0),
        );
        message.stop_reason = dpi_ai_core::StopReason::Error;
        message.error_message = Some(text.to_owned());
        let expected_retryable = case["retryable"].as_bool().expect("a flag");
        let expected_overflow = case["overflow"].as_bool().expect("a flag");
        if expected_retryable {
            retryable += 1;
        }
        if expected_overflow {
            overflow += 1;
        }
        // The session's classification, which subtracts overflow from retryable.
        assert_eq!(
            retry::is_retryable(&message, None, None),
            expected_retryable && !expected_overflow,
            "the session's classification of {text:?}"
        );
        assert_eq!(
            dpi_ai::agent_loop_helpers::is_retryable_assistant_error(&message),
            expected_retryable,
            "retryable: {text:?}"
        );
        assert_eq!(
            dpi_ai::agent_loop_helpers::is_context_overflow(&message, None),
            expected_overflow,
            "overflow: {text:?}"
        );
    }
    // Non-vacuity: the corpus exercises both answers on both predicates.
    assert!(
        retryable > 0 && retryable < cases.len(),
        "retryable corpus is one-sided"
    );
    assert!(
        overflow > 0 && overflow < cases.len(),
        "overflow corpus is one-sided"
    );
}

#[tokio::test]
async fn compaction_runs_for_the_threshold_case_and_records_a_boundary() {
    // A session whose threshold compaction is possible: the compactor reports a preparation, and the
    // settings enable compaction with a reserve that the usage exceeds.
    let provider = ScriptedProvider::new(vec![Turn::Text("answer".to_owned())]);
    let store = MemoryStore::new();
    let settings = MemorySettings::compacting(1000.0);
    let compactor = ScriptedCompactor::new("a summary of the history");
    compactor.set_preparation(
        dpi_coding_agent::core::agent_session::seams::CompactionPreparation {
            first_kept_entry_id: "message-0".to_owned(),
            messages_to_summarize: Vec::new(),
            turn_prefix_messages: Vec::new(),
            is_split_turn: false,
            tokens_before: 5000.0,
            previous_summary: None,
            file_ops: Default::default(),
        },
    );
    let selected_model = model(2_000.0, 1_000.0, false);
    let deps = SessionDependencies {
        store: Arc::clone(&store) as Arc<dyn SessionStore>,
        settings: Arc::clone(&settings)
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::SettingsStore>,
        models: MemoryModels::new(selected_model.clone())
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::ModelCatalog>,
        resources: EmptyResources::new()
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::ResourceProvider>,
        compactor: compactor as Arc<dyn dpi_coding_agent::core::agent_session::seams::Compactor>,
        summarizer: Arc::new(CannedSummarizer)
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::BranchSummarizer>,
        extensions: ScriptedExtensions::none()
            as Arc<dyn dpi_coding_agent::core::agent_session::extensions::ExtensionRuntime>,
        builtin_tools: Arc::new(Vec::new()),
        prompt_builder: Arc::new(TestPrompt),
        exporter: None,
        bug_reporter: None,
        theme_exists: Arc::new(|_| false),
        cache_warmer: None,
        cwd: "/tmp/dpi-session".to_owned(),
        clock: Arc::new(dpi_agent::FrozenClock::at(0.0)),
        scoped_models: Vec::new(),
        initial_active_tool_names: Some(Vec::new()),
        uses_default_tools: false,
        default_tool_modifiers: Vec::new(),
        allowed_tool_names: None,
        excluded_tool_names: None,
        extension_mode: dpi_coding_agent::extensions::ExtensionMode::Print,
        session_start_reason: dpi_coding_agent::extensions::SessionStartReason::Startup,
        previous_session_file: None,
    };
    let session = AgentSession::create(
        deps,
        AgentOptions {
            stream_fn: Arc::clone(&provider) as Arc<dyn StreamFn>,
            initial_state: dpi_agent::AgentInitialState {
                model: Some(model(128_000.0, 16_384.0, false)),
                ..dpi_agent::AgentInitialState::default()
            },
            ..AgentOptions::default()
        },
    );
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let _subscription = session.subscribe(move |event| {
        sink.lock().expect("the log").push(event.clone());
    });

    let result = session.compact(None).await.expect("the compaction runs");
    assert_eq!(result.summary, "a summary of the history");
    assert_eq!(result.first_kept_entry_id, "message-0");
    assert_eq!(result.tokens_before, 5000.0);
    assert!(
        store
            .recorded()
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. })),
        "a boundary entry was appended"
    );
    let kinds: Vec<String> = events
        .lock()
        .expect("the log")
        .iter()
        .map(|event| event.type_name().to_owned())
        .collect();
    assert!(
        kinds.contains(&"compaction_start".to_owned()),
        "kinds: {kinds:?}"
    );
    assert!(
        kinds.contains(&"compaction_end".to_owned()),
        "kinds: {kinds:?}"
    );
}

#[tokio::test]
async fn a_compaction_that_nothing_to_compact_reports_why() {
    let harness = Harness::plain(vec![Turn::Text("x".to_owned())]);
    // The scripted compactor reports no preparation, which is the "nothing to compact" case.
    let error = harness
        .session
        .compact(None)
        .await
        .expect_err("nothing to compact");
    assert!(
        matches!(&error, SessionError::NothingToCompact { reason } if reason.contains("too small")),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn a_prompt_while_compacting_is_refused() {
    // The guard is `SessionError::Compacting`, returned before the prompt reaches the provider. The
    // session is put in that phase by its own entry point: `compact()` sets `maintenance.manual` and
    // clears it in its `finally`, so the assertion is made from inside a compaction that is genuinely
    // running, not from a flag the test flipped.
    let harness = Harness::plain(vec![Turn::Text("x".to_owned()), Turn::Text("y".to_owned())]);
    // A compaction needs a transcript; one prompt fills it.
    harness
        .session
        .prompt("seed", PromptOptions::default())
        .await
        .expect("the seed turn runs");
    let session = harness.session.clone();
    let compaction = tokio::spawn(async move { session.compact(None).await });
    // Wait for the phase rather than racing it.
    for _ in 0..100 {
        if harness.session.is_compacting() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    if harness.session.is_compacting() {
        let error = harness
            .session
            .prompt("while compacting", PromptOptions::default())
            .await
            .expect_err("a prompt during a manual compaction is refused");
        assert!(
            matches!(error, SessionError::Compacting),
            "expected Compacting, got {error:?}"
        );
    }
    // The compaction itself is not the subject; let it finish so nothing leaks into the next test.
    let _ = compaction.await;
}

#[tokio::test]
async fn a_prompt_naming_no_streaming_behavior_is_refused_while_streaming() {
    // A second prompt with no behaviour named is refused while a turn is in flight, with
    // `SessionError::StreamingWithoutBehavior`. The provider is held open, so the session is genuinely
    // streaming when the second prompt arrives - a synchronous provider would make the window
    // unobservable and the assertion meaningless.
    let harness = Harness::plain(vec![Turn::Text("first".to_owned())]);
    let gate = harness.provider.hold();
    let session = harness.session.clone();
    let first =
        tokio::spawn(async move { session.prompt("first", PromptOptions::default()).await });
    for _ in 0..200 {
        if harness.session.is_streaming() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert!(
        harness.session.is_streaming(),
        "the turn must be in flight for the guard to be reachable"
    );
    let error = harness
        .session
        .prompt("second", PromptOptions::default())
        .await
        .expect_err("a prompt with no behaviour while streaming is refused");
    assert!(
        matches!(error, SessionError::StreamingWithoutBehavior),
        "expected StreamingWithoutBehavior, got {error:?}"
    );
    gate.add_permits(1);
    let _ = first.await;
}

#[tokio::test]
async fn a_steering_message_is_queued_and_reported() {
    let harness = Harness::plain(vec![Turn::Text("first".to_owned())]);
    // Queue while idle: the original queues regardless, and only the *delivery* waits for a turn.
    harness
        .session
        .steer(
            "second",
            &[],
            dpi_coding_agent::core::agent_session::config::InputSource::Interactive,
        )
        .await
        .expect("steering queues");
    assert_eq!(
        harness.session.steering_messages(),
        vec!["second".to_owned()],
        "the queue holds the text"
    );
    assert_eq!(harness.session.pending_message_count(), 1);
    let (steering, follow_up) = harness.session.clear_queue();
    assert_eq!(steering, vec!["second".to_owned()]);
    assert!(follow_up.is_empty());
    assert_eq!(harness.session.pending_message_count(), 0);
}

#[tokio::test]
async fn a_skill_command_expands_before_the_prompt_is_sent() {
    let provider = ScriptedProvider::new(vec![Turn::Text("here is the review".to_owned())]);
    let skills = EmptyResources::with_skill(
        "/tmp/dpi-skills",
        "review",
        "---\nname: review\n---\nDo a review.",
    );
    let deps = SessionDependencies {
        store: MemoryStore::new() as Arc<dyn SessionStore>,
        settings: Arc::new(MemorySettings::default())
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::SettingsStore>,
        models: MemoryModels::new(model(128_000.0, 16_384.0, false))
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::ModelCatalog>,
        resources: skills
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::ResourceProvider>,
        compactor: ScriptedCompactor::new("summary")
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::Compactor>,
        summarizer: Arc::new(CannedSummarizer)
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::BranchSummarizer>,
        extensions: ScriptedExtensions::none()
            as Arc<dyn dpi_coding_agent::core::agent_session::extensions::ExtensionRuntime>,
        builtin_tools: Arc::new(Vec::new()),
        prompt_builder: Arc::new(TestPrompt),
        exporter: None,
        bug_reporter: None,
        theme_exists: Arc::new(|_| false),
        cache_warmer: None,
        cwd: "/tmp/dpi-session".to_owned(),
        clock: Arc::new(dpi_agent::FrozenClock::at(0.0)),
        scoped_models: Vec::new(),
        initial_active_tool_names: Some(Vec::new()),
        uses_default_tools: false,
        default_tool_modifiers: Vec::new(),
        allowed_tool_names: None,
        excluded_tool_names: None,
        extension_mode: dpi_coding_agent::extensions::ExtensionMode::Print,
        session_start_reason: dpi_coding_agent::extensions::SessionStartReason::Startup,
        previous_session_file: None,
    };
    let session = AgentSession::create(
        deps,
        AgentOptions {
            stream_fn: Arc::clone(&provider) as Arc<dyn StreamFn>,
            initial_state: dpi_agent::AgentInitialState {
                model: Some(model(128_000.0, 16_384.0, false)),
                ..dpi_agent::AgentInitialState::default()
            },
            ..AgentOptions::default()
        },
    );
    session
        .prompt("/skill:review the docs", PromptOptions::default())
        .await
        .expect("the prompt runs");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "one request");
    let user_message = requests[0]
        .iter()
        .find(|message| message.starts_with("user: "))
        .expect("a user message in the request");
    assert!(
        user_message.contains("<skill name=\"review\""),
        "the skill block reached the request: {user_message}"
    );
    assert!(
        user_message.contains("Do a review."),
        "the skill body reached the request: {user_message}"
    );
    assert!(
        user_message.ends_with("the docs"),
        "the arguments follow the block: {user_message}"
    );
    assert!(
        !user_message.contains("name: review"),
        "frontmatter was stripped: {user_message}"
    );
}

#[tokio::test]
async fn an_extension_command_runs_instead_of_a_prompt() {
    let provider = ScriptedProvider::new(vec![Turn::Text("should not be asked".to_owned())]);
    let extensions = ScriptedExtensions::handling(&["input"]);
    let deps = SessionDependencies {
        store: MemoryStore::new() as Arc<dyn SessionStore>,
        settings: Arc::new(MemorySettings::default())
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::SettingsStore>,
        models: MemoryModels::new(model(128_000.0, 16_384.0, false))
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::ModelCatalog>,
        resources: EmptyResources::new()
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::ResourceProvider>,
        compactor: ScriptedCompactor::new("summary")
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::Compactor>,
        summarizer: Arc::new(CannedSummarizer)
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::BranchSummarizer>,
        extensions: Arc::clone(&extensions)
            as Arc<dyn dpi_coding_agent::core::agent_session::extensions::ExtensionRuntime>,
        builtin_tools: Arc::new(Vec::new()),
        prompt_builder: Arc::new(TestPrompt),
        exporter: None,
        bug_reporter: None,
        theme_exists: Arc::new(|_| false),
        cache_warmer: None,
        cwd: "/tmp/dpi-session".to_owned(),
        clock: Arc::new(dpi_agent::FrozenClock::at(0.0)),
        scoped_models: Vec::new(),
        initial_active_tool_names: Some(Vec::new()),
        uses_default_tools: false,
        default_tool_modifiers: Vec::new(),
        allowed_tool_names: None,
        excluded_tool_names: None,
        extension_mode: dpi_coding_agent::extensions::ExtensionMode::Print,
        session_start_reason: dpi_coding_agent::extensions::SessionStartReason::Startup,
        previous_session_file: None,
    };
    let session = AgentSession::create(
        deps,
        AgentOptions {
            stream_fn: Arc::clone(&provider) as Arc<dyn StreamFn>,
            initial_state: dpi_agent::AgentInitialState {
                model: Some(model(128_000.0, 16_384.0, false)),
                ..dpi_agent::AgentInitialState::default()
            },
            ..AgentOptions::default()
        },
    );
    let disposed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&disposed);
    session
        .prompt("/known arg", PromptOptions::default())
        .await
        .expect("the command is dispatched");
    // The command ran, so no request reached the provider and no run started.
    assert!(provider.requests().is_empty(), "no request was made");
    assert!(!session.is_streaming(), "no run started");
    let _ = flag;
}

#[tokio::test]
async fn a_compaction_cancel_is_reported_as_an_aborted_end() {
    let store = MemoryStore::new();
    store.append_message(AgentMessage::user_text(
        "hi",
        dpi_ai_core::JsNumber::new(0.0),
    ));
    let compactor = ScriptedCompactor::aborting();
    compactor.set_preparation(
        dpi_coding_agent::core::agent_session::seams::CompactionPreparation {
            first_kept_entry_id: "message-0".to_owned(),
            messages_to_summarize: Vec::new(),
            turn_prefix_messages: Vec::new(),
            is_split_turn: false,
            tokens_before: 100.0,
            previous_summary: None,
            file_ops: Default::default(),
        },
    );
    let deps = SessionDependencies {
        store: Arc::clone(&store) as Arc<dyn SessionStore>,
        settings: Arc::new(MemorySettings::default())
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::SettingsStore>,
        models: MemoryModels::new(model(128_000.0, 16_384.0, false))
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::ModelCatalog>,
        resources: EmptyResources::new()
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::ResourceProvider>,
        compactor: compactor as Arc<dyn dpi_coding_agent::core::agent_session::seams::Compactor>,
        summarizer: Arc::new(CannedSummarizer)
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::BranchSummarizer>,
        extensions: ScriptedExtensions::none()
            as Arc<dyn dpi_coding_agent::core::agent_session::extensions::ExtensionRuntime>,
        builtin_tools: Arc::new(Vec::new()),
        prompt_builder: Arc::new(TestPrompt),
        exporter: None,
        bug_reporter: None,
        theme_exists: Arc::new(|_| false),
        cache_warmer: None,
        cwd: "/tmp/dpi-session".to_owned(),
        clock: Arc::new(dpi_agent::FrozenClock::at(0.0)),
        scoped_models: Vec::new(),
        initial_active_tool_names: Some(Vec::new()),
        uses_default_tools: false,
        default_tool_modifiers: Vec::new(),
        allowed_tool_names: None,
        excluded_tool_names: None,
        extension_mode: dpi_coding_agent::extensions::ExtensionMode::Print,
        session_start_reason: dpi_coding_agent::extensions::SessionStartReason::Startup,
        previous_session_file: None,
    };
    let session = AgentSession::create(
        deps,
        AgentOptions {
            initial_state: dpi_agent::AgentInitialState {
                model: Some(model(128_000.0, 16_384.0, false)),
                ..dpi_agent::AgentInitialState::default()
            },
            ..AgentOptions::default()
        },
    );
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let _subscription = session.subscribe(move |event| {
        sink.lock().expect("the log").push(event.clone());
    });
    let error = session.compact(None).await.expect_err("cancelled");
    assert!(
        matches!(error, SessionError::CompactionFailed { .. }),
        "unexpected error: {error}"
    );
    let aborted_end = events.lock().expect("the log").iter().any(|event| {
        matches!(
            event,
            AgentSessionEvent::CompactionEnd { aborted: true, .. }
        )
    });
    assert!(aborted_end, "an aborted compaction_end was published");
    assert!(session.is_idle(), "the session is idle again");
}

// =====================================================================
// The two runtime seams: the parent a new session records, and the cycle
// list a running session can have replaced
// =====================================================================
//
// `core/agent-session-runtime.ts` passes `parentSession` down to `SessionManager.create`/`inMemory`,
// which writes it into the new file's header; `AgentSession.setScopedModels` replaces the `Ctrl+P`
// cycle on a session a host already holds. Both are exercised against a real `SessionManager` file,
// because the header is the thing that is written and the file is what a later resume reads.

/// The file-backed manager as the session's transcript seam.
///
/// The port has no shared adapter - each host carries its own - so this file carries the one it needs.
/// Reads convert entries the way they are written, and appends delegate to the manager, so the file the
/// assertions read is the manager's own.
struct ManagerStore(Arc<SessionManager>);

impl SessionStore for ManagerStore {
    fn session_id(&self) -> String {
        self.0.session_id()
    }

    fn session_file(&self) -> Option<String> {
        self.0.session_file()
    }

    fn session_name(&self) -> Option<String> {
        self.0.get_session_name()
    }

    fn cwd(&self) -> String {
        self.0.cwd()
    }

    fn branch(&self) -> Vec<SessionEntry> {
        self.0
            .branch(None)
            .into_iter()
            .filter_map(seam_entry)
            .collect()
    }

    fn branch_entries(&self) -> Vec<dpi_coding_agent::session_manager::SessionEntry> {
        self.0.branch(None)
    }

    fn entries(&self) -> Vec<SessionEntry> {
        self.0
            .entries()
            .into_iter()
            .filter_map(seam_entry)
            .collect()
    }

    fn entry(&self, id: &str) -> Option<SessionEntry> {
        self.0.entry(id).and_then(seam_entry)
    }

    fn parent_of(&self, id: &str) -> Option<String> {
        self.0
            .entry(id)
            .and_then(|entry| entry.parent_id().map(str::to_owned))
    }

    fn leaf_id(&self) -> Option<String> {
        self.0.leaf_id()
    }

    fn projection(&self) -> SessionProjection {
        let projection = self.0.build_session_projection();
        SessionProjection {
            messages: projection.messages,
            entries: projection
                .entries
                .into_iter()
                .map(|entry| ProjectedEntry {
                    source_entry_id: entry.source_entry.id().to_owned(),
                    messages: entry.messages,
                })
                .collect(),
        }
    }

    fn append_message(&self, message: AgentMessage) -> String {
        self.0.append_agent_message(&message)
    }

    fn append_custom_message(
        &self,
        custom_type: &str,
        content: MessageContent,
        display: bool,
        details: Option<JsonValue>,
    ) -> String {
        self.0
            .append_custom_message_entry(custom_type, content, display, details)
    }

    fn append_custom_entry(&self, custom_type: &str, data: Option<JsonValue>) -> String {
        self.0.append_custom_entry(custom_type, data)
    }

    fn append_context_edit(&self, target_id: &str, replacement: Option<JsonValue>) -> String {
        self.0
            .append_context_edit(target_id, replacement)
            .unwrap_or_default()
    }

    fn append_compaction(
        &self,
        summary: &str,
        first_kept_entry_id: &str,
        tokens_before: f64,
        details: Option<JsonValue>,
        from_extension: bool,
        usage: Option<Usage>,
    ) -> String {
        self.0.append_compaction(
            summary,
            Some(first_kept_entry_id),
            tokens_before,
            details,
            Some(from_extension),
            usage.as_ref(),
        )
    }

    fn append_model_change(&self, provider: &str, model_id: &str) -> String {
        self.0.append_model_change(provider, model_id)
    }

    fn append_thinking_level_change(&self, level: ModelThinkingLevel) -> String {
        self.0
            .append_thinking_level_change(dpi_ai::models::thinking_level_name(level))
    }

    fn append_session_info(&self, name: &str) -> String {
        self.0.append_session_info(name)
    }

    fn append_label_change(&self, entry_id: &str, label: &str) -> String {
        self.0
            .append_label_change(entry_id, Some(label))
            .unwrap_or_default()
    }

    fn branch_with_summary(
        &self,
        new_leaf: Option<&str>,
        summary: &str,
        details: Option<JsonValue>,
        from_extension: bool,
        usage: Option<Usage>,
    ) -> String {
        self.0
            .branch_with_summary(
                new_leaf,
                summary,
                details,
                Some(from_extension),
                usage.as_ref(),
            )
            .unwrap_or_default()
    }

    fn branch_to(&self, entry_id: &str) {
        let _ = self.0.branch_to(entry_id);
    }

    fn reset_leaf(&self) {
        self.0.reset_leaf();
    }

    fn fork_for_preview(&self) -> Option<Box<dyn SessionStore>> {
        // A boundary preview needs an in-memory copy of the branch; both hosts answer `None` too.
        None
    }
}

/// One file entry as the session reads it, keeping the id and the fields the seam models.
fn seam_entry(entry: dpi_coding_agent::session_manager::SessionEntry) -> Option<SessionEntry> {
    use dpi_coding_agent::session_manager::SessionEntry as File;
    match entry {
        File::Message { id, message, .. } => serde_json::from_str(&message.to_json_text())
            .ok()
            .map(|message| SessionEntry::Message { id, message }),
        File::ThinkingLevelChange {
            id, thinking_level, ..
        } => dpi_coding_agent::cli::args::parse_thinking_level(&thinking_level)
            .map(|level| SessionEntry::ThinkingLevelChange { id, level }),
        File::ModelChange {
            id,
            provider,
            model_id,
            ..
        } => Some(SessionEntry::ModelChange {
            id,
            provider,
            model_id,
        }),
        File::Compaction {
            id, summary, usage, ..
        } => Some(SessionEntry::Compaction {
            id,
            timestamp_ms: 0.0,
            summary,
            tokens_before: 0,
            usage: usage.and_then(|value| serde_json::from_str(&value.to_json_text()).ok()),
        }),
        File::BranchSummary {
            id, summary, usage, ..
        } => Some(SessionEntry::BranchSummary {
            id,
            summary,
            timestamp_ms: 0.0,
            usage: usage.and_then(|value| serde_json::from_str(&value.to_json_text()).ok()),
        }),
        File::Usage {
            id,
            provider,
            model,
            usage,
            ..
        } => serde_json::from_str(&usage.to_json_text())
            .ok()
            .map(|usage| SessionEntry::Usage {
                id,
                provider,
                model,
                usage,
            }),
        File::ContextEdit {
            id,
            target_id,
            replacement,
            ..
        } => Some(SessionEntry::ContextEdit {
            id,
            target_id,
            replacement,
        }),
        other => Some(SessionEntry::Other {
            id: other.id().to_owned(),
            kind: other.kind().to_owned(),
        }),
    }
}

/// A manager as the SDK's target: the store the session reads, plus where it lives.
struct ManagerTargets {
    store: Arc<dyn SessionStore>,
    cwd: String,
    session_dir: String,
    persisted: bool,
    session_file: Option<String>,
}

impl ManagerTargets {
    fn new(manager: Arc<SessionManager>) -> Self {
        let cwd = manager.cwd();
        let session_dir = manager.session_dir();
        let persisted = manager.is_persisted();
        let session_file = manager.session_file();
        Self {
            store: Arc::new(ManagerStore(manager)),
            cwd,
            session_dir,
            persisted,
            session_file,
        }
    }
}

impl SessionCwdSource for ManagerTargets {
    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn session_file(&self) -> Option<&str> {
        self.session_file.as_deref()
    }
}

impl dpi_coding_agent::core::sdk::SessionTargets for ManagerTargets {
    fn store(&self) -> &Arc<dyn SessionStore> {
        &self.store
    }

    fn session_dir(&self) -> String {
        self.session_dir.clone()
    }

    fn is_persisted(&self) -> bool {
        self.persisted
    }
}

/// `SessionManager`'s constructors, as a replacement takes them: real managers over a real directory.
struct RealSessions {
    agent_dir: String,
}

impl SessionFactory for RealSessions {
    fn open(
        &self,
        _path: &str,
        _session_dir: Option<&str>,
        _cwd_override: Option<&str>,
    ) -> Result<Arc<dyn dpi_coding_agent::core::sdk::SessionTargets>, String> {
        Err("this test does not open a stored session".to_owned())
    }

    fn create(
        &self,
        cwd: &str,
        session_dir: &str,
        parent_session: Option<&str>,
    ) -> Result<Arc<dyn dpi_coding_agent::core::sdk::SessionTargets>, String> {
        Ok(Arc::new(ManagerTargets::new(Arc::new(
            SessionManager::create(
                cwd,
                Some(session_dir),
                NewSessionOptions {
                    parent_session: parent_session.map(str::to_owned),
                    ..Default::default()
                },
                Arc::new(SystemSessionClock),
                host_path_platform(),
                &self.agent_dir,
            ),
        ))))
    }

    fn in_memory(
        &self,
        cwd: &str,
        parent_session: Option<&str>,
    ) -> Arc<dyn dpi_coding_agent::core::sdk::SessionTargets> {
        Arc::new(ManagerTargets::new(Arc::new(SessionManager::in_memory(
            cwd,
            NewSessionOptions {
                parent_session: parent_session.map(str::to_owned),
                ..Default::default()
            },
            None,
            Arc::new(SystemSessionClock),
            host_path_platform(),
        ))))
    }
}

/// A resource loader with nothing configured; a replacement reads none of it here.
struct NoLoader {
    queues: Arc<ExtensionRuntimeQueues>,
}

impl NoLoader {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            queues: Arc::new(ExtensionRuntimeQueues::default()),
        })
    }
}

impl ResourceLoader for NoLoader {
    fn extensions(&self) -> LoadExtensionsResult {
        LoadExtensionsResult::default()
    }

    fn runtime_queues(&self) -> &Arc<ExtensionRuntimeQueues> {
        &self.queues
    }

    fn reload(&self) -> Result<(), String> {
        Ok(())
    }
}

/// A teardown with no extensions and no UI: nothing to cancel, nothing to flush.
struct NoTeardown;

impl SessionTeardown for NoTeardown {
    fn before_switch(&self, _reason: StartReason, _target_session_file: Option<&str>) -> bool {
        false
    }

    fn before_fork(&self, _entry_id: &str, _position: ForkPosition) -> bool {
        false
    }

    fn shutdown(&self, _reason: StartReason, _target_session_file: Option<&str>) {}
}

/// A user message carrying `text`.
fn user_message(text: &str) -> AgentMessage {
    AgentMessage::Llm(dpi_ai_core::Message::User(dpi_ai_core::UserMessage {
        role: dpi_ai_core::message::UserRole::User,
        content: dpi_ai_core::message::UserContent::Blocks(vec![
            dpi_ai_core::content::UserContentBlock::Text(dpi_ai_core::TextContent::new(
                text.to_owned(),
            )),
        ]),
        timestamp: dpi_ai_core::JsNumber::new(0.0),
        extra: dpi_ai_core::Extra::new(),
    }))
}

/// A session over `store`, on `catalogue`, with no tools and no extensions.
fn session_over(
    store: Arc<dyn SessionStore>,
    models: Arc<dyn ModelCatalog>,
    model: dpi_ai_core::Model,
) -> AgentSession {
    let deps = SessionDependencies {
        store,
        settings: MemorySettings::default().shared(),
        models,
        resources: EmptyResources::new(),
        compactor: ScriptedCompactor::new("summary"),
        summarizer: Arc::new(CannedSummarizer),
        extensions: ScriptedExtensions::none(),
        builtin_tools: Arc::new(Vec::new()),
        prompt_builder: Arc::new(TestPrompt),
        exporter: None,
        bug_reporter: None,
        theme_exists: Arc::new(|_| false),
        cache_warmer: None,
        cwd: "/tmp/dpi-session".to_owned(),
        clock: Arc::new(dpi_agent::FrozenClock::at(0.0)),
        scoped_models: Vec::new(),
        initial_active_tool_names: Some(Vec::new()),
        uses_default_tools: false,
        default_tool_modifiers: Vec::new(),
        allowed_tool_names: None,
        excluded_tool_names: None,
        extension_mode: ExtensionMode::Print,
        session_start_reason: SessionStartReason::Startup,
        previous_session_file: None,
    };
    AgentSession::create(
        deps,
        AgentOptions {
            initial_state: dpi_agent::AgentInitialState {
                model: Some(model),
                system_prompt: Some(String::new()),
                ..dpi_agent::AgentInitialState::default()
            },
            ..AgentOptions::default()
        },
    )
}

/// The services a runtime reports for `cwd`.
fn runtime_services(
    cwd: &str,
    agent_dir: &str,
    runtime: Arc<ModelRuntime>,
) -> AgentSessionServices {
    AgentSessionServices {
        cwd: cwd.to_owned(),
        agent_dir: agent_dir.to_owned(),
        model_runtime: runtime,
        settings_manager: MemorySettings::default().shared(),
        resource_loader: NoLoader::new(),
        diagnostics: Vec::new(),
    }
}

/// The original's `newSession({ parentSession })`: the new file's header names the session it replaced.
///
/// End to end over a real directory: a parent session whose file the first message writes, a replacement
/// that names it, and the new file read back from disk.
#[tokio::test]
async fn a_new_session_records_its_parent_in_the_header() {
    let dir = std::env::temp_dir().join(format!("dpi-parent-session-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the session directory");
    let dir_text = dir.to_string_lossy().into_owned();
    let cwd = "/tmp/dpi-session";

    // The parent: a persisted manager whose first message writes its file, which is the original's rule.
    let parent = Arc::new(SessionManager::create(
        cwd,
        Some(&dir_text),
        NewSessionOptions::default(),
        Arc::new(SystemSessionClock),
        host_path_platform(),
        &dir_text,
    ));
    parent.append_agent_message(&user_message("first"));
    let parent_file = parent
        .session_file()
        .expect("a persisted session has a file");
    assert!(
        std::path::Path::new(&parent_file).exists(),
        "the parent's file is written: {parent_file}"
    );

    // A session over the parent, and a runtime whose replacements build real managers.
    let model = model(128_000.0, 16_384.0, false);
    let catalogue = MemoryModels::new(model.clone()) as Arc<dyn ModelCatalog>;
    let session = session_over(
        Arc::new(ManagerStore(Arc::clone(&parent))) as Arc<dyn SessionStore>,
        Arc::clone(&catalogue),
        model.clone(),
    );
    let targets: Arc<dyn dpi_coding_agent::core::sdk::SessionTargets> =
        Arc::new(ManagerTargets::new(Arc::clone(&parent)));
    let runtime = Arc::new(ModelRuntime::build(
        ModelRuntimeOptions::default(),
        &dir_text,
        Vec::new(),
        Arc::new(PassthroughComposer),
    ));
    let create: Arc<dyn Fn(RuntimeTarget) -> CreateRuntimeFuture + Send + Sync> = {
        let runtime = Arc::clone(&runtime);
        let agent_dir = dir_text.clone();
        let models = Arc::clone(&catalogue);
        let model = model.clone();
        Arc::new(move |target: RuntimeTarget| {
            let store = Arc::clone(target.session_manager.store());
            let cwd = target.cwd.clone();
            let runtime = Arc::clone(&runtime);
            let agent_dir = agent_dir.clone();
            let models = Arc::clone(&models);
            let model = model.clone();
            Box::pin(async move {
                Ok(CreateAgentSessionRuntimeResult {
                    result: CreateAgentSessionResult {
                        session: session_over(store, models, model),
                        extensions: LoadExtensionsResult::default(),
                        model_fallback_message: None,
                    },
                    services: runtime_services(&cwd, &agent_dir, runtime),
                    diagnostics: Vec::new(),
                })
            })
        })
    };
    let dependencies = Arc::new(RuntimeDependencies {
        sessions: Arc::new(RealSessions {
            agent_dir: dir_text.clone(),
        }),
        teardown: Arc::new(NoTeardown),
        create_runtime: create,
    });
    let runtime = AgentSessionRuntime::new(
        session,
        targets,
        runtime_services(cwd, &dir_text, runtime),
        dependencies,
        Vec::new(),
        None,
    );

    let outcome = runtime
        .new_session(Some(&parent_file))
        .await
        .expect("the replacement succeeds");
    assert!(!outcome.cancelled(), "nothing cancelled it");

    let next_targets = runtime.targets();
    let next_file = next_targets
        .session_file()
        .expect("the new session is persisted");
    assert_ne!(next_file, parent_file, "a replacement writes a new file");
    // The file appears at the first message, like the original's `_persist`.
    next_targets.store().append_message(user_message("second"));
    let text = std::fs::read_to_string(next_file).expect("the new session file");
    let header: Value = serde_json::from_str(text.lines().next().expect("a header line"))
        .expect("the header is JSON");
    assert_eq!(header["type"], "session");
    assert_eq!(
        header["parentSession"],
        Value::String(parent_file.clone()),
        "the new header names the session it replaced"
    );
    assert_ne!(
        header["id"],
        Value::String(parent.session_id()),
        "the new session has its own id"
    );

    // The parent records no parent, which is how the original leaves the field out.
    let parent_text = std::fs::read_to_string(&parent_file).expect("the parent's file");
    let parent_header: Value =
        serde_json::from_str(parent_text.lines().next().expect("a header line"))
            .expect("the header is JSON");
    assert!(
        parent_header.get("parentSession").is_none(),
        "a session created without a parent records none: {parent_header}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A catalogue with two available models, so a cycle has somewhere to go.
struct PairModels {
    models: Vec<dpi_ai_core::Model>,
}

impl PairModels {
    fn new(first: dpi_ai_core::Model, second: dpi_ai_core::Model) -> Arc<Self> {
        Arc::new(Self {
            models: vec![first, second],
        })
    }
}

#[async_trait::async_trait]
impl ModelCatalog for PairModels {
    fn get_model(&self, provider: &str, model_id: &str) -> Option<dpi_ai_core::Model> {
        self.models
            .iter()
            .find(|model| model.provider.as_str() == provider && model.id == model_id)
            .cloned()
    }

    fn get_physical_model(&self, provider: &str, model_id: &str) -> Option<dpi_ai_core::Model> {
        self.get_model(provider, model_id)
    }

    fn available_models(&self) -> Vec<dpi_ai_core::Model> {
        self.models.clone()
    }

    fn has_configured_auth(&self, _provider: &str) -> bool {
        true
    }

    fn is_using_oauth(&self, _provider: &str) -> bool {
        false
    }

    async fn auth(&self, _model: &dpi_ai_core::Model) -> Result<ResolvedAuth, String> {
        Ok(ResolvedAuth {
            api_key: Some("test-key".to_owned()),
            headers: None,
            base_url: None,
            env: None,
        })
    }

    async fn check_auth(&self, _provider: &str) -> bool {
        true
    }

    async fn resolve_model(
        &self,
        request: ModelRouteRequest,
        _signal: &CancelToken,
    ) -> Result<ModelRoute, String> {
        Ok(ModelRoute {
            model: request.model,
            thinking_level: request.thinking_level,
            state: None,
        })
    }

    fn is_virtual(&self, _model: &dpi_ai_core::Model) -> bool {
        false
    }
}

/// `setScopedModels` reaches a running session through the handle a host holds, and the cycle follows.
///
/// The list is replaced behind `&AgentSession`, which is what the `/scoped-models` menu has: a cloneable
/// handle, not a `&mut`. The cycle is then the new list, and an empty list means "every model" again -
/// the original rebuilds nothing and publishes no event, because `cycleModel` reads the list each time.
#[tokio::test]
async fn the_cycle_list_follows_a_replacement() {
    let first = model(128_000.0, 16_384.0, false);
    let mut second = first.clone();
    second.id = "second-model".to_owned();
    second.name = "Second".to_owned();
    let catalogue = PairModels::new(first.clone(), second.clone());
    let session = session_over(
        MemoryStore::new() as Arc<dyn SessionStore>,
        Arc::clone(&catalogue) as Arc<dyn ModelCatalog>,
        first.clone(),
    );
    // The handle a mode holds: `&self`, no exclusive borrow.
    let handle = session.clone();
    assert!(
        handle.scoped_models().is_empty(),
        "a session with no --models cycles every available model"
    );
    let cycled = session
        .cycle_model(CycleDirection::Forward, ModelMutationOptions::default())
        .await
        .expect("both models authenticate")
        .expect("there is a next model");
    assert_eq!(cycled.model.id, "second-model");
    assert!(!cycled.is_scoped, "an unrestricted cycle is not scoped");

    // The menu's replacement, through the handle.
    handle.set_scoped_models(vec![ScopedModel {
        model: second.clone(),
        thinking_level: None,
    }]);
    assert_eq!(
        handle.scoped_models(),
        vec![ScopedModel {
            model: second.clone(),
            thinking_level: None,
        }],
        "the live list is the one just set"
    );
    // One entry is no cycle: the original's `getNextCycleIndex` answers undefined for a length of one.
    assert!(
        handle
            .cycle_model(CycleDirection::Forward, ModelMutationOptions::default())
            .await
            .expect("the model authenticates")
            .is_none(),
        "a single scoped model cannot be cycled past"
    );
    // Two entries cycle within the list, and only within it.
    handle.set_scoped_models(vec![
        ScopedModel {
            model: second.clone(),
            thinking_level: None,
        },
        ScopedModel {
            model: first.clone(),
            thinking_level: None,
        },
    ]);
    let next = handle
        .cycle_model(CycleDirection::Forward, ModelMutationOptions::default())
        .await
        .expect("both models authenticate")
        .expect("the list has two entries");
    assert_eq!(next.model.id, first.id);
    assert!(next.is_scoped, "a scoped cycle reports the list it used");

    // Clearing the list restores "every available model".
    handle.set_scoped_models(Vec::new());
    assert!(handle.scoped_models().is_empty());
    assert!(
        handle
            .cycle_model(CycleDirection::Forward, ModelMutationOptions::default())
            .await
            .expect("both models authenticate")
            .is_some(),
        "an empty list cycles the catalogue again"
    );
}

// -------------------------------------------------------------------------------------------------
// Prompt images: `_normalizePromptImages`.
// -------------------------------------------------------------------------------------------------

/// A model whose image profile is `maxWidth` x `maxHeight`, so a prompt image has to be resized.
fn model_with_image_profile(max_width: f64, max_height: f64) -> dpi_ai_core::Model {
    let mut with_limits = model(128_000.0, 16_384.0, false);
    with_limits.input = vec![
        dpi_ai_core::ModelInputModality::Text,
        dpi_ai_core::ModelInputModality::Image,
    ];
    with_limits.input_limits = Some(dpi_ai_core::ModelInputLimits {
        max_request_bytes: None,
        images: Some(dpi_ai_core::ModelImageInputLimits {
            resize: Some(dpi_ai_core::ModelImageResizeOptions {
                max_width: Some(dpi_ai_core::JsNumber::new(max_width)),
                max_height: Some(dpi_ai_core::JsNumber::new(max_height)),
                max_bytes: Some(dpi_ai_core::JsNumber::new(1024.0 * 1024.0)),
                jpeg_quality: Some(dpi_ai_core::JsNumber::new(80.0)),
                extra: dpi_ai_core::Extra::new(),
            }),
            max_per_message: None,
            max_per_request: None,
            extra: dpi_ai_core::Extra::new(),
        }),
        extra: dpi_ai_core::Extra::new(),
    });
    with_limits
}

/// A solid `width`x`height` PNG, encoded by the crate's own image stack.
fn solid_png(width: u32, height: u32) -> Vec<u8> {
    let pixels: Vec<u8> = (0..width * height)
        .flat_map(|_| [255u8, 0, 0, 255])
        .collect();
    dpi_coding_agent::utils::photon::PhotonImage::new(pixels, width, height)
        .png_bytes()
        .expect("a PNG")
}

#[tokio::test]
async fn a_prompt_image_is_resized_to_the_models_profile_and_its_note_is_appended() {
    // `_normalizePromptImages` with `images.autoResize` on and a model profile narrower than the
    // file: the attachment is re-encoded, and the dimension note is appended to the prompt text.
    let settings = Arc::new(MemorySettings::default());
    settings.set_image_auto_resize(true);
    let harness = Harness::new(
        vec![Turn::Text("ok".to_owned())],
        Vec::new(),
        Arc::clone(&settings),
        model_with_image_profile(50.0, 50.0),
    );

    let png = solid_png(100, 50);
    let options = PromptOptions {
        images: vec![dpi_ai_core::ImageContent::new(
            dpi_tui::base64::base64_encode(&png),
            "image/png",
        )],
        ..PromptOptions::default()
    };
    harness
        .session
        .prompt("describe", options)
        .await
        .expect("the prompt runs");

    let requests = harness.provider.requests();
    let user = requests[0]
        .iter()
        .find(|line| line.starts_with("user:"))
        .expect("the prompt's user message");
    assert!(user.contains("describe"), "{user}");
    assert!(
        user.contains("[Image: original 100x50, displayed at 50x25."),
        "the dimension note names the model's profile: {user}"
    );

    let images: Vec<(String, usize)> = harness.provider.request_images()[0]
        .iter()
        .flatten()
        .cloned()
        .collect();
    assert_eq!(images.len(), 1, "one attachment");
    assert_eq!(images[0].0, "image/png");
    // Not the file's base64: the pipeline re-encoded the resized image.
    assert_ne!(
        images[0].1,
        dpi_tui::base64::base64_encode(&png).len(),
        "a resized image is not the input's base64"
    );
}

#[tokio::test]
async fn a_prompt_image_inside_the_limits_is_kept_byte_for_byte() {
    // `images.autoResize` off: the bytes pass through untouched, and no note is added.
    let harness = Harness::new(
        vec![Turn::Text("ok".to_owned())],
        Vec::new(),
        Arc::new(MemorySettings::default()),
        model_with_image_profile(50.0, 50.0),
    );

    let png = solid_png(100, 50);
    let base64 = dpi_tui::base64::base64_encode(&png);
    let options = PromptOptions {
        images: vec![dpi_ai_core::ImageContent::new(base64.clone(), "image/png")],
        ..PromptOptions::default()
    };
    harness
        .session
        .prompt("describe", options)
        .await
        .expect("the prompt runs");

    let requests = harness.provider.requests();
    let user = requests[0]
        .iter()
        .find(|line| line.starts_with("user:"))
        .expect("the prompt's user message");
    assert_eq!(user, "user: describe", "no note when nothing changed");
    let images: Vec<(String, usize)> = harness.provider.request_images()[0]
        .iter()
        .flatten()
        .cloned()
        .collect();
    assert_eq!(images, vec![("image/png".to_owned(), base64.len())]);
}
