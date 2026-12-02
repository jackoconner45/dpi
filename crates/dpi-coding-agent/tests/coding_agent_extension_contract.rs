// The Rust extension contract: every event tag, every reply, and the trait a host dispatches through.
//
// There is no TypeScript oracle for this module, and that is deliberate. The contract is not a
// translated API: the original's 32 `on` overloads are inference syntax, and its `ExtensionHandler`
// returns a different `R` per event. What is preserved is behaviour, and it is checked against the
// original three ways:
//
//   1. **The event set is exhaustive.** `EVENT_TAGS` here is asserted equal to the tags the
//      TypeScript union declares, so an event that exists upstream and not here is a failure rather
//      than a silent omission. `tools/suites/coding_agent_extension_contract.mjs` records that list by
//      importing `core/extensions/types.ts`.
//   2. **Every reply is accepted by exactly the events the original accepts it on.** `applies_to` is
//      the whole of that rule, and each case below is the original's per-event `R`.
//   3. **Dispatch is per-extension and a failure is isolated**, which is what the original's
//      throwing-handler handling does.

use std::path::Path;

use async_trait::async_trait;
use dpi_coding_agent::extensions::{
    AgentActivityOutcome, Extension, ExtensionError, ExtensionEvent, ExtensionHost, ExtensionMode,
    ExtensionReply, InputSource, ResourcePaths, SessionStartReason, ToolCallVeto, TrustAnswer,
};
use serde_json::Value;

/// Every event tag the contract carries, in the order the original's union lists them.
///
/// The two UI events (`ui_prompt_start`, `ui_prompt_end`) are absent because the UI half of the
/// contract is the TUI's; `the_ui_events_are_the_excluded_ones` records that as a decision.
const EVENT_TAGS: &[&str] = &[
    "after_provider_response",
    "agent_before_settle",
    "agent_end",
    "agent_settled",
    "agent_start",
    "before_agent_start",
    "before_provider_headers",
    "before_provider_request",
    "cache_warming_decision",
    "context",
    "context_with_system",
    "input",
    "mcp_servers_change",
    "message_end",
    "message_start",
    "message_update",
    "model_select",
    "project_trust",
    "provider_stream_event",
    "resources_discover",
    "session_before_compact",
    "session_before_fork",
    "session_before_switch",
    "session_before_tree",
    "session_compact",
    "session_compact_failed",
    "session_info_changed",
    "session_shutdown",
    "session_start",
    "session_tree",
    "thinking_level_select",
    "tool_call",
    "tool_execution_end",
    "tool_execution_start",
    "tool_execution_update",
    "tool_result",
    "turn_end",
    "turn_start",
    "user_bash",
];

/// The recorded UI tags, which the contract deliberately leaves to the TUI.
fn recorded_ui_tags() -> Option<Vec<String>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_extension_contract.json");
    let text = std::fs::read_to_string(&path).ok()?;
    let value: Value = serde_json::from_str(&text).expect("the fixture is JSON");
    Some(
        value["uiTags"]
            .as_array()
            .expect("uiTags is an array")
            .iter()
            .map(|tag| tag.as_str().expect("a tag is a string").to_owned())
            .collect(),
    )
}

/// The recorded tag list, from the TypeScript union.
fn recorded_tags() -> Option<Vec<String>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_extension_contract.json");
    let text = std::fs::read_to_string(&path).ok()?;
    let value: Value = serde_json::from_str(&text).expect("the fixture is JSON");
    Some(
        value["eventTags"]
            .as_array()
            .expect("eventTags is an array")
            .iter()
            .map(|tag| tag.as_str().expect("a tag is a string").to_owned())
            .collect(),
    )
}

/// One extension that records what it saw and answers with a fixed reply.
struct Recorder {
    name: String,
    seen: Vec<String>,
    reply: ExtensionReply,
    fail: bool,
}

#[async_trait]
impl Extension for Recorder {
    fn name(&self) -> &str {
        &self.name
    }

    async fn on_event(
        &mut self,
        event: &ExtensionEvent,
        _host: &dyn ExtensionHost,
    ) -> Result<ExtensionReply, ExtensionError> {
        self.seen.push(event.tag().to_owned());
        if self.fail {
            return Err(ExtensionError::new(
                self.name.clone(),
                event.tag(),
                "deliberate failure",
            ));
        }
        Ok(self.reply.clone())
    }
}

/// A minimal host, which is what a headless run looks like.
struct TestHost {
    cwd: String,
    idle: bool,
}

impl ExtensionHost for TestHost {
    fn mode(&self) -> ExtensionMode {
        ExtensionMode::Print
    }

    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn is_idle(&self) -> bool {
        self.idle
    }

    fn is_project_trusted(&self) -> bool {
        false
    }
}

/// Every tag the contract declares is unique and covered by `EVENT_TAGS`.
#[test]
fn every_event_the_union_declares_has_a_tag() {
    // A body for every variant, so a new one cannot be added without appearing here.
    let events = vec![
        ExtensionEvent::ProjectTrust {
            cwd: "/w".to_owned(),
        },
        ExtensionEvent::ResourcesDiscover {
            cwd: "/w".to_owned(),
            reason: dpi_coding_agent::extensions::DiscoverReason::Startup,
        },
        ExtensionEvent::McpServersChange { servers: vec![] },
        ExtensionEvent::SessionStart {
            reason: SessionStartReason::Startup,
            previous_session_file: None,
        },
        ExtensionEvent::SessionInfoChanged { name: None },
        ExtensionEvent::SessionBeforeSwitch {
            reason: dpi_coding_agent::extensions::SessionSwitchReason::New,
            target_session_file: None,
        },
        ExtensionEvent::SessionBeforeFork { entry_id: None },
        ExtensionEvent::SessionBeforeCompact {
            tokens_before: dpi_ai_core::JsNumber::new(1.0),
            preparation: dpi_ai_core::JsonValue::Null,
            branch_entries: Vec::new(),
            custom_instructions: None,
            reason: "manual".to_owned(),
            will_retry: false,
        },
        ExtensionEvent::SessionCompact {
            summary: "s".to_owned(),
            tokens_before: dpi_ai_core::JsNumber::new(1.0),
        },
        ExtensionEvent::SessionCompactFailed {
            message: "m".to_owned(),
        },
        ExtensionEvent::SessionShutdown {
            by_extension: false,
        },
        ExtensionEvent::SessionBeforeTree {
            entry_id: None,
            preparation: dpi_ai_core::JsonValue::Null,
        },
        ExtensionEvent::SessionTree { entry_id: None },
        ExtensionEvent::Context {
            messages: Vec::new(),
        },
        ExtensionEvent::ContextWithSystem {
            messages: Vec::new(),
        },
        ExtensionEvent::CacheWarmingDecision {
            decision: dpi_ai_core::JsonValue::Null,
        },
        ExtensionEvent::BeforeProviderRequest {
            payload: dpi_ai_core::JsonValue::Null,
        },
        ExtensionEvent::BeforeProviderHeaders {
            headers: dpi_ai_core::JsonValue::Null,
        },
        ExtensionEvent::AfterProviderResponse {
            response: dpi_ai_core::JsonValue::Null,
        },
        ExtensionEvent::ProviderStreamEvent {
            event: dpi_ai_core::JsonValue::Null,
        },
        ExtensionEvent::BeforeAgentStart {
            kind: dpi_coding_agent::extensions::AgentStartKind::User,
            system_prompt: String::new(),
            system_prompt_options: dpi_ai_core::JsonValue::Null,
            prompt: None,
            images: Vec::new(),
            message: None,
        },
        ExtensionEvent::AgentStart,
        ExtensionEvent::AgentEnd {
            outcome: AgentActivityOutcome::Completed,
            messages: Vec::new(),
        },
        ExtensionEvent::AgentBeforeSettle,
        ExtensionEvent::AgentSettled,
        ExtensionEvent::TurnStart,
        ExtensionEvent::TurnEnd,
        ExtensionEvent::MessageStart,
        ExtensionEvent::MessageUpdate,
        ExtensionEvent::MessageEnd {
            message: dpi_agent::AgentMessage::user_text("hi", dpi_ai_core::JsNumber::new(1.0)),
        },
        ExtensionEvent::ToolExecutionStart {
            tool_name: "bash".to_owned(),
            tool_call_id: "1".to_owned(),
        },
        ExtensionEvent::ToolExecutionUpdate {
            tool_name: "bash".to_owned(),
            tool_call_id: "1".to_owned(),
        },
        ExtensionEvent::ToolExecutionEnd {
            tool_name: "bash".to_owned(),
            tool_call_id: "1".to_owned(),
            is_error: false,
        },
        ExtensionEvent::ModelSelect {
            source: dpi_coding_agent::extensions::ModelSelectSource::Set,
        },
        ExtensionEvent::ThinkingLevelSelect {
            level: "high".to_owned(),
        },
        ExtensionEvent::UserBash {
            command: "ls".to_owned(),
        },
        ExtensionEvent::Input {
            source: InputSource::Interactive,
            text: "hi".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
        },
        ExtensionEvent::ToolCall {
            tool_name: "bash".to_owned(),
            input: dpi_ai_core::JsonValue::Null,
            tool_call_id: "call-1".to_owned(),
        },
        ExtensionEvent::ToolResult {
            tool_name: "bash".to_owned(),
            tool_call_id: "call-1".to_owned(),
            parent_tool_call_id: None,
            input: dpi_ai_core::JsonValue::Null,
            content: Vec::new(),
            structured_content: None,
            is_error: false,
            usage: None,
            details: None,
        },
    ];
    let tags: Vec<&str> = events.iter().map(ExtensionEvent::tag).collect();
    assert_eq!(tags.len(), EVENT_TAGS.len(), "the event list is incomplete");
    for tag in &tags {
        assert!(
            EVENT_TAGS.contains(tag),
            "{tag} is not in EVENT_TAGS, so the expected list is stale"
        );
    }
    let mut unique = tags.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), tags.len(), "two events share a tag");
}

/// The recorded tags come from the original, so this asserts against the TypeScript rather than
/// against the port's own idea of the list.
#[test]
fn the_event_set_is_the_originals() {
    let Some(recorded) = recorded_tags() else {
        eprintln!("skipped: the fixture is absent; regenerate it with tools/gen-golden.mjs");
        return;
    };
    let mut ours: Vec<String> = EVENT_TAGS.iter().map(|tag| (*tag).to_owned()).collect();
    ours.sort();
    let mut theirs = recorded.clone();
    theirs.sort();
    let missing: Vec<&String> = theirs.iter().filter(|tag| !ours.contains(tag)).collect();
    let extra: Vec<&String> = ours.iter().filter(|tag| !theirs.contains(tag)).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "the event set differs from the original: missing {missing:?}, extra {extra:?}"
    );
}

/// The UI events the original declares are exactly the ones the contract leaves out.
#[test]
fn the_ui_events_are_the_excluded_ones() {
    let Some(ui) = recorded_ui_tags() else {
        eprintln!("skipped: the fixture is absent; regenerate it with tools/gen-golden.mjs");
        return;
    };
    assert!(
        !ui.is_empty(),
        "the original declares UI events, so this test is not vacuous"
    );
    for tag in &ui {
        assert!(
            !EVENT_TAGS.contains(&tag.as_str()),
            "{tag} is a UI event and must not be in the contract"
        );
    }
}

/// `applies_to` is the original's per-event `R`, and nothing else.
#[test]
fn a_reply_applies_to_exactly_the_events_the_original_accepts_it_on() {
    let cases: Vec<(ExtensionReply, &[&str])> = vec![
        (ExtensionReply::None, EVENT_TAGS),
        (
            ExtensionReply::Messages(Vec::new()),
            &["context", "context_with_system"],
        ),
        (ExtensionReply::Trust(TrustAnswer::Yes), &["project_trust"]),
        (
            ExtensionReply::Block(ToolCallVeto {
                reason: None,
                end_turn: false,
            }),
            &["tool_call"],
        ),
        (
            ExtensionReply::ToolResult(dpi_coding_agent::extensions::ToolResultEdit {
                content: Some(Vec::new()),
                ..Default::default()
            }),
            &["tool_result"],
        ),
        (
            ExtensionReply::Payload(dpi_ai_core::JsonValue::Null),
            &["before_provider_request"],
        ),
        (
            ExtensionReply::Resources(ResourcePaths::default()),
            &["resources_discover"],
        ),
        (
            ExtensionReply::Veto { reason: None },
            &["turn_end", "agent_before_settle"],
        ),
        (
            ExtensionReply::Cancel { reason: None },
            &[
                "session_before_switch",
                "session_before_fork",
                "session_before_compact",
                "session_before_tree",
            ],
        ),
    ];
    for (reply, accepted) in cases {
        for tag in EVENT_TAGS {
            let should = accepted.contains(tag);
            assert_eq!(
                reply.applies_to(tag),
                should,
                "{reply:?} on {tag}: expected applies_to = {should}"
            );
        }
    }
}

/// `context_with_system` is a distinct event with the same reply, which is easy to lose.
#[test]
fn the_context_events_are_distinct_but_share_their_reply() {
    assert_eq!(
        ExtensionEvent::Context {
            messages: Vec::new()
        }
        .tag(),
        "context"
    );
    assert_eq!(
        ExtensionEvent::ContextWithSystem {
            messages: Vec::new()
        }
        .tag(),
        "context_with_system"
    );
    assert_ne!(
        ExtensionEvent::Context {
            messages: Vec::new()
        }
        .tag(),
        ExtensionEvent::ContextWithSystem {
            messages: Vec::new()
        }
        .tag(),
        "the two context events must keep the original's two tags"
    );
    // The dispatch key is the tag, so a host that needs the distinction reads the field.
    let reply = ExtensionReply::Messages(Vec::new());
    assert!(reply.applies_to("context"));
    assert!(reply.applies_to("context_with_system"));
}

/// An extension is dispatched per event, keeps state between them, and a failure is its own.
#[tokio::test]
async fn an_extension_sees_every_event_and_keeps_its_state() {
    let host = TestHost {
        cwd: "/w".to_owned(),
        idle: true,
    };
    let mut recorder = Recorder {
        name: "recorder".to_owned(),
        seen: Vec::new(),
        reply: ExtensionReply::none(),
        fail: false,
    };
    for event in [
        ExtensionEvent::SessionStart {
            reason: SessionStartReason::Startup,
            previous_session_file: None,
        },
        ExtensionEvent::TurnStart,
        ExtensionEvent::TurnEnd,
    ] {
        let reply = recorder.on_event(&event, &host).await.expect("no failure");
        assert_eq!(reply, ExtensionReply::None);
    }
    assert_eq!(recorder.seen, ["session_start", "turn_start", "turn_end"]);

    // And a failing handler reports which extension and which event.
    let mut failing = Recorder {
        name: "broken".to_owned(),
        seen: Vec::new(),
        reply: ExtensionReply::none(),
        fail: true,
    };
    let error = failing
        .on_event(&ExtensionEvent::AgentStart, &host)
        .await
        .expect_err("the recorder was told to fail");
    assert_eq!(error.extension, "broken");
    assert_eq!(error.event, "agent_start");
    assert_eq!(
        error.to_string(),
        "extension broken failed handling agent_start: deliberate failure"
    );
}

/// A host that implements only the required members is a host, which is what makes one possible for
/// a headless run.
#[test]
fn a_minimal_host_needs_only_four_answers() {
    let host = TestHost {
        cwd: "/work".to_owned(),
        idle: false,
    };
    assert_eq!(host.mode(), ExtensionMode::Print);
    assert_eq!(host.cwd(), "/work");
    assert!(!host.is_idle());
    assert!(!host.is_project_trusted());
    // The defaulted members answer without a session behind them.
    assert!(host.thinking_level().is_none());
    assert_eq!(host.system_prompt(), "");
    assert!(!host.has_pending_messages());
    assert!(!host.mode().has_ui());
    assert!(ExtensionMode::Tui.has_ui());
    assert!(ExtensionMode::Rpc.has_ui());
}

/// A trust answer is decided or it is not; `Undecided` is the only one that leaves the question open.
#[test]
fn only_a_decided_trust_answer_settles_the_question() {
    assert!(TrustAnswer::Yes.is_decided());
    assert!(TrustAnswer::No.is_decided());
    assert!(!TrustAnswer::Undecided.is_decided());
}
