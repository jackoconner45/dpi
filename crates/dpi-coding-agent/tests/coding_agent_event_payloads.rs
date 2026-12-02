// What a JavaScript handler actually reads off the events whose payload was restored.
//
// The crate's `ExtensionEvent` was thin: `MessageEnd` carried nothing, `BeforeAgentStart` only a
// `kind`, and `Input` lacked its images and delivery. That is fine for a Rust extension, because the
// payload rides the dedicated `ExtensionRuntime` method's parameters instead. A **scripted** one
// reads `event.message` and `event.systemPrompt` off the object the host serialises, so a thin event
// is a handler that silently receives `undefined`.
//
// Each case drives a real `.js` extension through the QuickJS engine and asserts the value the
// handler saw, so the round trip - event to JSON, into the VM, back out - is what is compared.

use dpi_agent::AgentMessage;
use dpi_ai_core::{JsNumber, JsonValue};

use dpi_coding_agent::extensions::js::api::HostBridge;
use dpi_coding_agent::extensions::js::registry::ScriptedExtensions;
use dpi_coding_agent::extensions::{
    AgentStartKind, ExtensionEvent, ExtensionHost, ExtensionMode, ExtensionReply,
};

/// A headless host.
struct TestHost;

impl ExtensionHost for TestHost {
    fn mode(&self) -> ExtensionMode {
        ExtensionMode::Print
    }

    fn cwd(&self) -> &str {
        "/work"
    }

    fn is_idle(&self) -> bool {
        true
    }

    fn is_project_trusted(&self) -> bool {
        true
    }
}

/// Loads one extension from its source, returning it and its diagnostics.
fn load(source: &str) -> ScriptedExtensions {
    let mut extensions = ScriptedExtensions::new(HostBridge::new("/work", "print"));
    extensions
        .add_scripted("probe", "/ext/probe.js", source)
        .expect("the source loads");
    extensions
}

/// A user message with one text block, as the session builds it.
fn user_message(text: &str) -> AgentMessage {
    AgentMessage::user_text(text, JsNumber::new(1_700_000_000_000.0))
}

#[tokio::test]
async fn a_message_end_handler_reads_the_message() {
    // The handler answers with the message's role, read off the event. A thin event would make this
    // `undefined`, and the reply would be `None`.
    let mut extensions = load(
        r#"
        module.exports = function (api) {
            api.on("message_end", (event) => {
                const message = event.message;
                if (!message) return undefined;
                if (message.role !== "user") return undefined;
                return { message: { ...message, role: "user" } };
            });
        };
        "#,
    );

    let outcome = extensions
        .dispatch(
            &ExtensionEvent::MessageEnd {
                message: user_message("hello"),
            },
            &TestHost,
        )
        .await;
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    let reply = outcome.last_reply();
    assert!(
        matches!(reply, ExtensionReply::Message(_)),
        "the handler did not see the message, so it answered {reply:?}"
    );
}

#[tokio::test]
async fn an_input_handler_reads_the_text_and_its_source() {
    let mut extensions = load(
        r#"
        module.exports = function (api) {
            api.on("input", (event) => {
                if (event.source !== "rpc") return undefined;
                if (!event.text.includes("secret")) return undefined;
                return { action: "handled" };
            });
        };
        "#,
    );

    let outcome = extensions
        .dispatch(
            &ExtensionEvent::Input {
                text: "the secret".to_owned(),
                images: Vec::new(),
                source: dpi_coding_agent::extensions::InputSource::Rpc,
                streaming_behavior: None,
            },
            &TestHost,
        )
        .await;
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(
        outcome.last_reply(),
        ExtensionReply::Input(
            dpi_coding_agent::core::agent_session::extensions::InputDecision::Handled
        ),
        "the handler consumed the input it should have seen"
    );
}

#[tokio::test]
async fn a_before_agent_start_handler_reads_the_rendered_prompt() {
    // The original renders the prompt before dispatch and lets a handler replace it, so
    // `event.systemPrompt` is what a handler keys on rather than a status flag.
    let mut extensions = load(
        r#"
        module.exports = function (api) {
            api.on("before_agent_start", (event) => {
                if (typeof event.systemPrompt !== "string") return undefined;
                if (!event.systemPrompt.includes("Available tools")) return undefined;
                return { systemPrompt: event.systemPrompt + "\nExtra rule." };
            });
        };
        "#,
    );

    let outcome = extensions
        .dispatch(
            &ExtensionEvent::BeforeAgentStart {
                kind: AgentStartKind::User,
                system_prompt: "You are dpi.\nAvailable tools: bash".to_owned(),
                system_prompt_options: JsonValue::Null,
                prompt: Some("do the thing".to_owned()),
                images: Vec::new(),
                message: None,
            },
            &TestHost,
        )
        .await;
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    match outcome.last_reply() {
        ExtensionReply::BeforeAgentStart(result) => {
            let prompt = result
                .system_prompt
                .expect("the handler replaced the prompt");
            assert!(
                prompt.ends_with("Extra rule."),
                "the replacement was not carried: {prompt}"
            );
        }
        other => panic!("expected a prompt replacement, got {other:?}"),
    }
}

#[tokio::test]
async fn a_session_before_compact_handler_reads_what_would_be_compacted() {
    let mut extensions = load(
        r#"
        module.exports = function (api) {
            api.on("session_before_compact", (event) => {
                if (event.reason !== "threshold") return undefined;
                if (!event.willRetry) return undefined;
                if (!Array.isArray(event.branchEntries)) return undefined;
                return { cancel: true, reason: "not now" };
            });
        };
        "#,
    );

    let outcome = extensions
        .dispatch(
            &ExtensionEvent::SessionBeforeCompact {
                tokens_before: JsNumber::new(30_000.0),
                preparation: JsonValue::parse(r#"{"firstKeptEntryId":"e1"}"#).expect("JSON"),
                branch_entries: vec![JsonValue::parse(r#"{"type":"message"}"#).expect("JSON")],
                custom_instructions: None,
                reason: "threshold".to_owned(),
                will_retry: true,
            },
            &TestHost,
        )
        .await;
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    // `session_before_compact` answers with `BeforeCompactReply`, not a bare `Cancel`: the original's
    // `SessionBeforeCompactResult` carries a summary as well as the decision, so a handler may replace
    // the summary a model would otherwise be asked for. A port that mapped it to `Cancel` would drop
    // that, which is why this asserts the richer variant.
    match outcome.last_reply() {
        ExtensionReply::BeforeCompact(result) => {
            assert!(result.cancel, "the handler cancelled the compaction");
            assert_eq!(result.reason.as_deref(), Some("not now"));
        }
        other => panic!("the handler did not see the compaction it was asked about: {other:?}"),
    }
}
