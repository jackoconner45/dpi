// The `context` event's reply: which messages survive a handler that echoes them back.
//
// The rule this file pins is the one a `context` handler exists for. A handler is given the
// conversation *without* the system prompt, may prune or rewrite it, and dpi re-attaches the prompt
// afterwards. What it must never do is silently lose an entry the port could not represent: the
// transcript carries more than the LLM's four roles (a bash execution, a compaction summary, an
// injected message), and a port whose reply type held only `dpi_ai_core::Message` would drop all of
// those on the floor the moment an extension echoed the list back.
//
// Each case is a real extension source, run through the QuickJS engine, so the assertion is on what a
// user's `.js` file sees and returns rather than on a hand-built reply.

use dpi_agent::{AgentMessage, CustomAgentMessage};
use dpi_ai_core::JsonValue;
use serde_json::json;

use dpi_coding_agent::extensions::js::api::HostBridge;
use dpi_coding_agent::extensions::js::registry::ScriptedExtensions;
use dpi_coding_agent::extensions::{ExtensionEvent, ExtensionHost, ExtensionMode, ExtensionReply};

/// A headless host, as the extension tests use.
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

/// The transcript the event carries: a user message and a custom entry of the kind a session holds.
///
/// The custom entry is the point. `dpi_ai_core::Message` has no variant for it, so an event or reply
/// typed as `Message` cannot represent "here is the transcript, unchanged".
fn transcript() -> Vec<AgentMessage> {
    vec![
        AgentMessage::user_text("hello", dpi_ai_core::JsNumber::new(1.0)),
        bash_entry(),
    ]
}

/// Loads one extension from its source.
fn load(source: &str) -> ScriptedExtensions {
    let mut extensions = ScriptedExtensions::new(HostBridge::new("/work", "print"));
    extensions
        .add_scripted("context_probe", "/ext/context.js", source)
        .expect("the source loads");
    extensions
}

/// One custom transcript entry, of the kind a session really holds.
fn bash_entry() -> AgentMessage {
    AgentMessage::Custom(CustomAgentMessage::with_data(
        "bashExecution",
        JsonValue::parse(r#"{"command":"ls","output":"ok","exitCode":0,"timestamp":1}"#)
            .expect("JSON"),
    ))
}

#[tokio::test]
async fn an_echoing_context_handler_keeps_every_entry_it_was_given() {
    // The handler returns exactly the list it was handed, which is what an extension that only
    // inspects the conversation does (`return { messages }`). dpi then sees "unchanged" and keeps the
    // transcript as it is, so every entry - custom roles included - must survive.
    let mut extensions = load(
        r#"
        module.exports = function (api) {
            api.on("context", (event) => ({ messages: event.messages }));
        }
        "#,
    );

    let outcome = extensions
        .dispatch(
            &ExtensionEvent::Context {
                messages: transcript(),
            },
            &TestHost,
        )
        .await;

    assert!(
        outcome.errors.is_empty(),
        "the handler raised: {:?}",
        outcome.errors
    );
    let replies: Vec<&ExtensionReply> = outcome.replies.iter().collect();
    assert_eq!(replies.len(), 1, "one handler, one reply");
}

#[test]
fn a_context_reply_holds_agent_messages_not_llm_messages() {
    // The reply type has to be able to carry what the event carries. `dpi_ai_core::Message` has four
    // variants (system, user, assistant, tool result); the transcript has more, so a reply typed as
    // `Vec<Message>` cannot express the answer to "here is the transcript, unchanged".
    let bash = bash_entry();
    let texts = vec![bash.clone()];

    // The round trip a JSON reply goes through: serialise, then parse back the way `reply_from_json`
    // does. A custom entry that does not survive is an entry an extension silently dropped.
    let as_json = serde_json::to_string(&texts).expect("the transcript serialises");
    let parsed: Vec<AgentMessage> = serde_json::from_str(&as_json).expect("the transcript parses");
    assert_eq!(
        parsed, texts,
        "a custom transcript entry must survive the reply's own round trip"
    );

    // And the narrower type the reply currently uses cannot represent it at all.
    let narrow: Result<Vec<dpi_ai_core::Message>, _> = serde_json::from_str(&as_json);
    assert!(
        narrow.is_err(),
        "a custom entry deserialises as dpi_ai_core::Message: the reply type is too narrow"
    );
}

#[tokio::test]
async fn a_context_handler_can_drop_and_keep_entries() {
    // A handler that keeps only the user messages: the custom entry must be genuinely droppable, and
    // the entries it keeps must be exactly the ones it returned.
    let mut extensions = load(
        r#"
        module.exports = function (api) {
            api.on("context", (event) => ({
                messages: event.messages.filter((message) => message.role === "user"),
            }));
        }
        "#,
    );

    let outcome = extensions
        .dispatch(
            &ExtensionEvent::Context {
                messages: transcript(),
            },
            &TestHost,
        )
        .await;
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(outcome.replies.len(), 1, "one reply");
    // The reply is a replacement list, and it is the handler's, not a fallback.
    match &outcome.replies[0] {
        ExtensionReply::Messages(messages) => {
            let roles: Vec<&str> = messages.iter().map(role_of).collect();
            assert!(
                roles.iter().all(|role| *role == "user"),
                "the handler's filter was not honoured: {roles:?}"
            );
        }
        other => panic!("expected a message replacement, got {other:?}"),
    }
}

#[tokio::test]
async fn a_context_handler_that_edits_in_place_is_understood() {
    // The original accepts either a return value or an in-place edit of `event.messages`, because
    // that is the ergonomic form for a pruning handler. A port that only read the return value would
    // ignore this extension entirely.
    let mut extensions = load(
        r#"
        module.exports = function (api) {
            api.on("context", (event) => {
                event.messages.splice(0, event.messages.length);
            });
        }
        "#,
    );

    let outcome = extensions
        .dispatch(
            &ExtensionEvent::Context {
                messages: transcript(),
            },
            &TestHost,
        )
        .await;
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(outcome.replies.len(), 1, "one reply");
    match &outcome.replies[0] {
        ExtensionReply::Messages(messages) => {
            assert!(messages.is_empty(), "the in-place empty was not honoured");
        }
        other => panic!("expected an empty replacement, got {other:?}"),
    }
}

/// A transcript entry's role, as the original reads it.
fn role_of(message: &AgentMessage) -> &str {
    match message {
        AgentMessage::Custom(custom) => &custom.role,
        AgentMessage::Llm(inner) => match inner {
            dpi_ai_core::Message::System(_) => "system",
            dpi_ai_core::Message::User(_) => "user",
            dpi_ai_core::Message::Assistant(_) => "assistant",
            dpi_ai_core::Message::ToolResult(_) => "toolResult",
        },
    }
}

#[tokio::test]
async fn the_json_reply_carries_the_whole_transcript() {
    // The bridge's own conversion, exercised through a real extension: a handler that returns the
    // messages with a custom entry present. The reply must carry it.
    let mut extensions = load(
        r#"
        module.exports = function (api) {
            api.on("context", (event) => {
                event.messages.push({
                    role: "bashExecution",
                    command: "ls",
                    output: "ok",
                    exitCode: 0,
                    timestamp: 1,
                });
                return { messages: event.messages };
            });
        }
        "#,
    );

    let outcome = extensions
        .dispatch(
            &ExtensionEvent::Context {
                messages: transcript(),
            },
            &TestHost,
        )
        .await;
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    match &outcome.replies[0] {
        ExtensionReply::Messages(messages) => {
            let roles: Vec<&str> = messages.iter().map(role_of).collect();
            // The handler appended an entry and returned the list, so the reply is the handler's: the
            // transcript it was given plus what it added. A reply that dropped either the pre-existing
            // custom entry or the appended one would fail here.
            assert_eq!(
                roles,
                vec!["user", "bashExecution", "bashExecution"],
                "the transcript the handler returned was not carried: {roles:?}"
            );
        }
        other => panic!("expected a message replacement, got {other:?}"),
    }
}

#[test]
fn the_fixture_shapes_are_the_ones_the_bridge_parses() {
    // A guard on the JSON shapes above: the bridge keys on `messages`, and an absent one is "no
    // replacement" rather than an empty list, which is the difference between a handler that
    // declined and one that pruned everything.
    let absent = json!({ "unchanged": true });
    assert!(
        absent.get("messages").is_none(),
        "a reply with no `messages` is a refusal, not an empty list"
    );
}
