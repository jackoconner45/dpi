// The extension runner against its golden fixture.
//
// Each case replays the scripted extensions the generator used and compares the runner's *decision*
// with the value recorded from the TypeScript implementation. Ids and timestamps are projected away
// by `transcript`, as they are in `tools/suites/coding_agent_extension_runner.mjs`.

use std::cell::RefCell;

use dpi_agent::AgentMessage;
use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::{
    Api, Extra, JsNumber, JsonObject, ProviderId, StopReason, SystemMessage, Tool, Usage,
};
use dpi_coding_agent::core::agent_session::extensions::{
    BoundaryContextPreview, InputDecision, SessionBoundaryDraft,
};
use dpi_coding_agent::core::extensions::runner::{BeforeAgentStartTrigger, ExtensionRunner};
use dpi_coding_agent::extensions::js::registry::reply_from_json;
use dpi_coding_agent::extensions::{
    DiscoverReason, ExtensionEvent, ExtensionReply, InputSource, SessionSwitchReason, TrustDecision,
};
use dpi_coding_agent::messages::MessageContent;
use serde_json::{Value as Json, json};

const FIXTURE: &str = include_str!("fixtures/coding_agent_extension_runner.json");

/// Loads one inline extension, named by the path in the fixture.
fn add(runner: &mut ExtensionRunner, path: &str, body: &str) {
    runner
        .add_scripted(
            path,
            path,
            &format!("module.exports = function (api) {{ {body} }};"),
        )
        .unwrap_or_else(|error| panic!("{path} loads: {error}"));
}

/// A user message with one text block, at the fixture's timestamp.
fn user(text: &str) -> AgentMessage {
    AgentMessage::user_text(text, JsNumber::new(1.0))
}

/// An assistant message with one text block, at the fixture's timestamp.
fn assistant(text: &str) -> AgentMessage {
    let mut message = dpi_ai_core::AssistantMessage::pending(
        Api::from("openai-completions"),
        ProviderId::from("openai"),
        "mock",
        JsNumber::new(1.0),
    );
    message.content = vec![dpi_ai_core::TextContent::new(text).into()];
    message.stop_reason = StopReason::Stop;
    AgentMessage::assistant(message)
}

/// A system message, with optional tool declarations.
fn system(text: &str, with_tools: bool) -> AgentMessage {
    let tools = if with_tools {
        Some(vec![Tool {
            name: "read".to_owned(),
            description: "reads".to_owned(),
            parameters: JsonObject::new(),
            constrained_sampling: None,
            extra: Extra::new(),
        }])
    } else {
        None
    };
    AgentMessage::system(SystemMessage {
        role: dpi_ai_core::message::SystemRole::System,
        content: dpi_ai_core::message::SystemContent::Text(text.to_owned()),
        sections: None,
        tools_added: tools,
        tools_removed: None,
        timestamp: JsNumber::new(1.0),
        extra: Extra::new(),
    })
}

/// Roles and text only, the way the generator discards minted ids and timestamps.
fn transcript(messages: &[AgentMessage]) -> Json {
    Json::Array(
        messages
            .iter()
            .map(|message| {
                let value = serde_json::to_value(message).expect("a message serializes");
                let text = match &value["content"] {
                    Json::String(text) => text.clone(),
                    Json::Array(blocks) => blocks
                        .iter()
                        .map(|block| block.get("text").and_then(Json::as_str).unwrap_or_default())
                        .collect(),
                    _ => String::new(),
                };
                json!({ "role": value["role"], "text": text })
            })
            .collect(),
    )
}

/// `JsNumber` is an f64, but the fixture records whole numbers as JSON integers.
fn whole_number(value: f64) -> Json {
    if value.fract() == 0.0 && value.is_finite() {
        Json::from(value as i64)
    } else {
        Json::from(value)
    }
}

/// Normalizes the wire's f64 numbers so a whole `3.0` compares equal to the fixture's `3`.
fn normalize_numbers(value: &Json) -> Json {
    match value {
        Json::Number(number) => number
            .as_f64()
            .map(whole_number)
            .unwrap_or_else(|| value.clone()),
        Json::Array(entries) => Json::Array(entries.iter().map(normalize_numbers).collect()),
        Json::Object(entries) => Json::Object(
            entries
                .iter()
                .map(|(key, value)| (key.clone(), normalize_numbers(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn text_block(text: &str) -> UserContentBlock {
    serde_json::from_value(json!({ "type": "text", "text": text })).expect("a text block")
}

fn usage(total: u64) -> Usage {
    serde_json::from_value(json!({
        "input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0,
        "totalTokens": total,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 },
    }))
    .expect("a usage block")
}

/// The base tool result every `tool_result` case starts from.
fn tool_result_event() -> ExtensionEvent {
    ExtensionEvent::ToolResult {
        tool_name: "read".to_owned(),
        tool_call_id: "call-1".to_owned(),
        parent_tool_call_id: None,
        input: json!({ "path": "/work/a.txt" }).into(),
        content: vec![text_block("raw")],
        structured_content: Some(json!({ "lines": 1 }).into()),
        is_error: false,
        usage: Some(usage(3)),
        details: Some(json!({ "kind": "read" }).into()),
    }
}

fn projected_result(edit: Option<dpi_coding_agent::extensions::ToolResultEdit>) -> Json {
    let Some(edit) = edit else {
        return Json::Null;
    };
    let content = edit
        .content
        .unwrap_or_default()
        .iter()
        .map(|block| {
            serde_json::to_value(block)
                .expect("a content block serializes")
                .get("text")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned()
        })
        .collect::<Vec<_>>();
    json!({
        "content": content,
        "hasStructuredContent": edit.structured_content.is_some(),
        "structuredContent": edit.structured_content.map(Json::from).unwrap_or(Json::Null),
        "details": edit.details.map(Json::from).unwrap_or(Json::Null),
        "isError": edit.is_error.map(Json::Bool).unwrap_or(Json::Null),
        "usageTotal": edit
            .usage
            .map(|value| whole_number(value.total_tokens.get()))
            .unwrap_or(Json::Null),
    })
}

fn context_input() -> Vec<AgentMessage> {
    vec![
        system("base prompt", true),
        user("one"),
        system("second prompt", false),
        assistant("two"),
    ]
}

fn message_end_scripts() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "roleChange",
            r#"api.on("message_end", (event) => ({ message: { ...event.message, role: "user" } }));"#,
        ),
        (
            "rewrite",
            r#"api.on("message_end", (event) => {
            const blocks = (event.message.content ?? []).map((block) => block.type === "text" ? { ...block, text: block.text.toUpperCase() } : block);
            return { message: { ...event.message, content: blocks } };
        });"#,
        ),
        ("observe", r#"api.on("message_end", () => undefined);"#),
        (
            "thrower",
            r#"api.on("message_end", () => { throw new Error("handler exploded"); });"#,
        ),
        (
            "second",
            r#"api.on("message_end", (event) => ({ message: { ...event.message, content: [...event.message.content, { type: "text", text: "added" }] } }));"#,
        ),
    ]
}

fn tool_result_scripts() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "contentOnly",
            r#"api.on("tool_result", () => ({ content: [{ type: "text", text: "redacted" }] }));"#,
        ),
        (
            "contentWithStructured",
            r#"api.on("tool_result", () => ({ content: [{ type: "text", text: "redacted" }], structuredContent: { lines: 0 } }));"#,
        ),
        (
            "detailsOnly",
            r#"api.on("tool_result", () => ({ details: { kind: "redacted" } }));"#,
        ),
        (
            "isErrorOnly",
            r#"api.on("tool_result", () => ({ isError: true }));"#,
        ),
        (
            "usageOnly",
            r#"api.on("tool_result", () => ({ usage: { input: 9, output: 9, cacheRead: 0, cacheWrite: 0, totalTokens: 18, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } } }));"#,
        ),
        ("observe", r#"api.on("tool_result", () => undefined);"#),
        (
            "thrower",
            r#"api.on("tool_result", () => { throw new Error("tool_result exploded"); });"#,
        ),
        (
            "second",
            r#"api.on("tool_result", () => ({ details: { kind: "second" } }));"#,
        ),
    ]
}

fn context_scripts() -> Vec<(&'static str, &'static str)> {
    vec![
        ("observe", r#"api.on("context", () => undefined);"#),
        (
            "echoReturned",
            r#"api.on("context", (event) => ({ messages: event.messages }));"#,
        ),
        (
            "dropFirst",
            r#"api.on("context", (event) => ({ messages: event.messages.slice(1) }));"#,
        ),
        (
            "editInPlace",
            r#"api.on("context", (event) => { event.messages.push({ role: "user", content: [{ type: "text", text: "pushed" }], timestamp: 1 }); });"#,
        ),
        (
            "thrower",
            r#"api.on("context", () => { throw new Error("context exploded"); });"#,
        ),
    ]
}

fn input_scripts() -> Vec<(&'static str, &'static str)> {
    vec![
        ("observe", r#"api.on("input", () => undefined);"#),
        (
            "transform",
            r#"api.on("input", (event) => ({ action: "transform", text: event.text.toUpperCase() }));"#,
        ),
        (
            "handled",
            r#"api.on("input", () => ({ action: "handled" }));"#,
        ),
        (
            "thrower",
            r#"api.on("input", () => { throw new Error("input exploded"); });"#,
        ),
    ]
}

fn payload_scripts() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "observe",
            r#"api.on("before_provider_request", () => undefined);"#,
        ),
        (
            "replace",
            r#"api.on("before_provider_request", () => ({ replaced: true }));"#,
        ),
        (
            "thrower",
            r#"api.on("before_provider_request", () => { throw new Error("payload exploded"); });"#,
        ),
    ]
}

fn projected_input(decision: InputDecision) -> Json {
    match decision {
        InputDecision::Continue => json!({ "action": "continue", "text": null, "images": 0 }),
        InputDecision::Handled => json!({ "action": "handled", "text": null, "images": 0 }),
        InputDecision::Transform { text, images } => json!({
            "action": "transform",
            "text": text,
            "images": images.map(|images| images.len()).unwrap_or(0),
        }),
    }
}

fn projected_message_content(content: &MessageContent) -> Json {
    match content {
        MessageContent::Text(text) => Json::String(text.clone()),
        MessageContent::Blocks(blocks) => Json::Array(
            blocks
                .iter()
                .map(|block| {
                    serde_json::to_value(block)
                        .expect("a content block serializes")
                        .get("text")
                        .cloned()
                        .unwrap_or(Json::Null)
                })
                .collect(),
        ),
    }
}

fn preview(entries: &[SessionBoundaryDraft]) -> BoundaryContextPreview {
    BoundaryContextPreview {
        context_entries: Vec::new(),
        context_messages: Vec::new(),
        llm_messages: Vec::new(),
        pending_messages: Vec::new(),
        can_continue: entries.is_empty(),
    }
}

fn draft_json(entry: &SessionBoundaryDraft) -> Json {
    match entry {
        SessionBoundaryDraft::Custom { custom_type, data } => json!({
            "type": "custom",
            "customType": custom_type,
            "data": data.clone().map(Json::from).unwrap_or(Json::Null),
        }),
        other => panic!("the fixture only uses custom drafts, got {other:?}"),
    }
}

/// Replays one case and returns the runner's decision plus its reported error messages.
async fn run_case(group: &str, name: &str) -> (Json, Vec<String>) {
    match (group, name) {
        ("message_end", "two_extensions_thread_the_message") => {
            let scripts = message_end_scripts();
            let rewrite = scripts
                .iter()
                .find(|(candidate, _)| *candidate == "rewrite")
                .unwrap()
                .1;
            let second = scripts
                .iter()
                .find(|(candidate, _)| *candidate == "second")
                .unwrap()
                .1;
            let mut runner = ExtensionRunner::new("/work");
            add(&mut runner, "/ext/first.ts", rewrite);
            add(&mut runner, "/ext/second.ts", second);
            let returned = runner
                .emit_message_end(ExtensionEvent::MessageEnd {
                    message: assistant("hi"),
                })
                .await;
            (
                json!({ "returned": returned.map(|message| transcript(&[message])).unwrap_or(Json::Null) }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("tool_result", "two_extensions_merge_member_by_member") => {
            let scripts = tool_result_scripts();
            let content_only = scripts
                .iter()
                .find(|(candidate, _)| *candidate == "contentOnly")
                .unwrap()
                .1;
            let second = scripts
                .iter()
                .find(|(candidate, _)| *candidate == "second")
                .unwrap()
                .1;
            let mut runner = ExtensionRunner::new("/work");
            add(&mut runner, "/ext/first.ts", content_only);
            add(&mut runner, "/ext/second.ts", second);
            let returned = runner.emit_tool_result(tool_result_event()).await;
            (
                json!({ "returned": projected_result(returned) }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("context", "two_extensions_chain") => {
            let scripts = context_scripts();
            let drop_first = scripts
                .iter()
                .find(|(candidate, _)| *candidate == "dropFirst")
                .unwrap()
                .1;
            let edit = scripts
                .iter()
                .find(|(candidate, _)| *candidate == "editInPlace")
                .unwrap()
                .1;
            let mut runner = ExtensionRunner::new("/work");
            add(&mut runner, "/ext/first.ts", drop_first);
            add(&mut runner, "/ext/second.ts", edit);
            let returned = runner.emit_context(context_input()).await;
            (
                json!({ "messages": transcript(&returned) }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("input", "transform_then_handled") => {
            let mut runner = ExtensionRunner::new("/work");
            add(
                &mut runner,
                "/ext/first.ts",
                r#"api.on("input", (event) => ({ action: "transform", text: event.text + "-a" }));"#,
            );
            add(
                &mut runner,
                "/ext/second.ts",
                r#"api.on("input", (event) => event.text === "hello-a" ? { action: "handled" } : undefined);"#,
            );
            let decision = runner
                .emit_input("hello", &[], InputSource::Interactive, None)
                .await;
            (
                projected_input(decision),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("before_provider_request", "last_replacement_wins") => {
            let mut runner = ExtensionRunner::new("/work");
            add(
                &mut runner,
                "/ext/first.ts",
                r#"api.on("before_provider_request", () => ({ order: 1 }));"#,
            );
            add(
                &mut runner,
                "/ext/middle.ts",
                r#"api.on("before_provider_request", () => undefined);"#,
            );
            add(
                &mut runner,
                "/ext/last.ts",
                r#"api.on("before_provider_request", () => ({ order: 2 }));"#,
            );
            let payload = runner
                .emit_before_provider_request(json!({ "original": true }).into())
                .await;
            (
                json!({ "payload": Json::from(payload) }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("message_end", name) => {
            let scripts = message_end_scripts();
            let body = scripts
                .iter()
                .find(|(candidate, _)| *candidate == name)
                .map(|(_, body)| *body)
                .unwrap_or_else(|| panic!("unknown message_end case {name}"));
            let mut runner = ExtensionRunner::new("/work");
            add(&mut runner, &format!("/ext/message_end_{name}.ts"), body);
            let returned = runner
                .emit_message_end(ExtensionEvent::MessageEnd {
                    message: assistant("hi"),
                })
                .await;
            (
                json!({ "returned": returned.map(|message| transcript(&[message])).unwrap_or(Json::Null) }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("tool_result", name) => {
            let scripts = tool_result_scripts();
            let body = scripts
                .iter()
                .find(|(candidate, _)| *candidate == name)
                .map(|(_, body)| *body)
                .unwrap_or_else(|| panic!("unknown tool_result case {name}"));
            let mut runner = ExtensionRunner::new("/work");
            add(&mut runner, &format!("/ext/tool_result_{name}.ts"), body);
            let returned = runner.emit_tool_result(tool_result_event()).await;
            (
                json!({ "returned": projected_result(returned) }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("context", name) => {
            let scripts = context_scripts();
            let body = scripts
                .iter()
                .find(|(candidate, _)| *candidate == name)
                .map(|(_, body)| *body)
                .unwrap_or_else(|| panic!("unknown context case {name}"));
            let mut runner = ExtensionRunner::new("/work");
            add(&mut runner, &format!("/ext/context_{name}.ts"), body);
            let returned = runner.emit_context(context_input()).await;
            (
                json!({ "messages": transcript(&returned) }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("context_with_system", name) => {
            let body = match name {
                "observe" => r#"api.on("context_with_system", () => undefined);"#,
                "dropLeadingSystem" => {
                    r#"api.on("context_with_system", (event) => ({ messages: event.messages.slice(1) }));"#
                }
                "replaceHead" => {
                    r#"api.on("context_with_system", (event) => ({ messages: [{ role: "system", content: "replaced", timestamp: 1 }, ...event.messages.slice(1)] }));"#
                }
                _ => panic!("unknown context_with_system case {name}"),
            };
            let mut runner = ExtensionRunner::new("/work");
            add(
                &mut runner,
                &format!("/ext/context_with_system_{name}.ts"),
                body,
            );
            let returned = runner.emit_context(context_input()).await;
            (
                json!({ "messages": transcript(&returned) }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("input", name) => {
            let scripts = input_scripts();
            let body = scripts
                .iter()
                .find(|(candidate, _)| *candidate == name)
                .map(|(_, body)| *body)
                .unwrap_or_else(|| panic!("unknown input case {name}"));
            let mut runner = ExtensionRunner::new("/work");
            add(&mut runner, &format!("/ext/input_{name}.ts"), body);
            let decision = runner
                .emit_input("hello", &[], InputSource::Interactive, None)
                .await;
            (
                projected_input(decision),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("before_provider_request", name) => {
            let scripts = payload_scripts();
            let body = scripts
                .iter()
                .find(|(candidate, _)| *candidate == name)
                .map(|(_, body)| *body)
                .unwrap_or_else(|| panic!("unknown payload case {name}"));
            let mut runner = ExtensionRunner::new("/work");
            add(&mut runner, &format!("/ext/payload_{name}.ts"), body);
            let payload = runner
                .emit_before_provider_request(json!({ "original": true }).into())
                .await;
            (
                json!({ "payload": Json::from(payload) }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("resources_discover", "two_extensions_accumulate") => {
            let mut runner = ExtensionRunner::new("/work");
            add(
                &mut runner,
                "/ext/a.ts",
                r#"api.on("resources_discover", () => ({ skillPaths: ["/a/skills"], themePaths: ["/a/themes"] }));"#,
            );
            add(
                &mut runner,
                "/ext/b.ts",
                r#"api.on("resources_discover", () => ({ skillPaths: ["/b/skills"], promptPaths: ["/b/prompts"] }));"#,
            );
            let paths = runner
                .emit_resources_discover("/work", DiscoverReason::Startup)
                .await;
            let tagged =
                |paths: &[dpi_coding_agent::core::agent_session::extensions::OfferedPath]| {
                    Json::Array(
                    paths
                        .iter()
                        .map(|path| json!({ "path": path.path, "extensionPath": path.extension_path }))
                        .collect(),
                )
                };
            (
                json!({
                    "skillPaths": tagged(&paths.skill_paths),
                    "promptPaths": tagged(&paths.prompt_paths),
                    "themePaths": tagged(&paths.theme_paths),
                }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("session_before_switch", "first_cancellation_wins") => {
            let mut runner = ExtensionRunner::new("/work");
            add(
                &mut runner,
                "/ext/first.ts",
                r#"api.on("session_before_switch", () => ({ cancel: false }));"#,
            );
            add(
                &mut runner,
                "/ext/second.ts",
                r#"api.on("session_before_switch", () => ({ cancel: true, reason: "busy" }));"#,
            );
            add(
                &mut runner,
                "/ext/third.ts",
                r#"api.on("session_before_switch", () => ({ cancel: true, reason: "never reached" }));"#,
            );
            let event = ExtensionEvent::SessionBeforeSwitch {
                reason: SessionSwitchReason::New,
                target_session_file: Some("/work/s.jsonl".to_owned()),
            };
            let result = runner.emit(&event).await;
            let projected = match result {
                Some(ExtensionReply::Cancel { reason }) => {
                    json!({ "cancel": true, "reason": reason })
                }
                _ => json!({ "cancel": false, "reason": Json::Null }),
            };
            (
                projected,
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("cache_warming_decision", "last_override_wins") => {
            let mut runner = ExtensionRunner::new("/work");
            add(
                &mut runner,
                "/ext/first.ts",
                r#"api.on("cache_warming_decision", () => ({ action: "warm" }));"#,
            );
            add(
                &mut runner,
                "/ext/second.ts",
                r#"api.on("cache_warming_decision", () => ({ action: "stop" }));"#,
            );
            let action = runner.emit_cache_warming_decision("skip").await;
            (
                json!({ "action": action }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("before_agent_start", "prompt_chains_and_messages_accumulate") => {
            let mut runner = ExtensionRunner::new("/work");
            add(
                &mut runner,
                "/ext/first.ts",
                r#"api.on("before_agent_start", () => ({ systemPrompt: "FORCED-PROMPT" }));"#,
            );
            add(
                &mut runner,
                "/ext/second.ts",
                r#"api.on("before_agent_start", (event) => ({
                    message: { customType: "note", content: "second saw: " + event.systemPrompt, display: true },
                    systemPrompt: event.systemPrompt + "+second",
                }));"#,
            );
            add(
                &mut runner,
                "/ext/third.ts",
                r#"api.on("before_agent_start", (event) => ({
                    message: { customType: "third", content: "third saw: " + event.systemPrompt, display: false },
                }));"#,
            );
            let outcome = runner
                .emit_before_agent_start(
                    BeforeAgentStartTrigger::User {
                        prompt: "hello".to_owned(),
                        images: Vec::new(),
                    },
                    &dpi_coding_agent::core::system_prompt::BuildSystemPromptOptions {
                        cwd: "/work".to_owned(),
                        custom_prompt: Some("base".to_owned()),
                        ..Default::default()
                    },
                )
                .await;
            let messages = outcome
                .messages
                .iter()
                .map(|message| {
                    json!({
                        "customType": message.custom_type,
                        "content": projected_message_content(&message.content),
                        "display": message.display,
                    })
                })
                .collect::<Vec<_>>();
            (
                json!({
                    "forcedSystemPrompt": outcome.options.force_system_prompt,
                    "messageCount": messages.len(),
                    "messages": messages,
                }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("before_agent_start", "an_observing_handler_contributes_nothing") => {
            let mut runner = ExtensionRunner::new("/work");
            add(
                &mut runner,
                "/ext/observe.ts",
                r#"api.on("before_agent_start", () => undefined);"#,
            );
            let outcome = runner
                .emit_before_agent_start(
                    BeforeAgentStartTrigger::Custom {
                        message:
                            json!({ "customType": "seed", "content": "seeded", "display": true })
                                .into(),
                    },
                    &dpi_coding_agent::core::system_prompt::BuildSystemPromptOptions {
                        cwd: "/work".to_owned(),
                        ..Default::default()
                    },
                )
                .await;
            (
                json!({
                    "forcedSystemPrompt": outcome.options.force_system_prompt,
                    "messageCount": outcome.messages.len(),
                    "selectedTools": outcome.options.selected_tools,
                }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("boundary", "drafts_and_continue_thread_through_handlers") => {
            let seen = RefCell::new(Vec::new());
            let mut runner = ExtensionRunner::new("/work");
            add(
                &mut runner,
                "/ext/first.ts",
                r#"api.on("turn_end", (event) => {
                    return { entries: [{ type: "custom", customType: "note", data: { sawEntries: event.entries.length, sawContinue: event.continue, canContinue: event.context.canContinue } }], continue: true };
                });"#,
            );
            add(
                &mut runner,
                "/ext/second.ts",
                r#"api.on("turn_end", (event) => {
                    return { entries: [...event.entries, { type: "custom", customType: "second", data: { sawEntries: event.entries.length, sawContinue: event.continue, canContinue: event.context.canContinue } }] };
                });"#,
            );
            let result = runner
                .emit_boundary(&ExtensionEvent::TurnEnd, |entries| {
                    seen.borrow_mut().push(entries.len());
                    Ok(preview(entries))
                })
                .await
                .expect("the previews build");
            (
                json!({
                    "drafts": result.entries.iter().map(draft_json).collect::<Vec<_>>(),
                    "continue": result.continue_run,
                    "valid": result.valid,
                    "previewCalls": seen.into_inner(),
                }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("boundary", "an_invalid_preview_discards_the_drafts") => {
            let mut builds = 0;
            let mut runner = ExtensionRunner::new("/work");
            add(
                &mut runner,
                "/ext/first.ts",
                r#"api.on("agent_before_settle", () => ({ entries: [{ type: "custom", customType: "note" }], continue: true }));"#,
            );
            let result = runner
                .emit_boundary(&ExtensionEvent::AgentBeforeSettle, |_| {
                    builds += 1;
                    if builds > 1 {
                        return Err("the preview could not be built".to_owned());
                    }
                    Ok(preview(&[]))
                })
                .await
                .expect("the first preview builds");
            (
                json!({
                    "draftCount": result.entries.len(),
                    "continue": result.continue_run,
                    "valid": result.valid,
                }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        ("project_trust", "undecided_falls_through_and_the_first_decision_wins") => {
            let mut runner = ExtensionRunner::new("/work");
            add(
                &mut runner,
                "/ext/undecided.ts",
                r#"api.on("project_trust", () => ({ trusted: "undecided" }));"#,
            );
            add(
                &mut runner,
                "/ext/thrower.ts",
                r#"api.on("project_trust", () => { throw new Error("trust exploded"); });"#,
            );
            add(
                &mut runner,
                "/ext/decided.ts",
                r#"api.on("project_trust", () => ({ trusted: "no", remember: true }));"#,
            );
            add(
                &mut runner,
                "/ext/never.ts",
                r#"api.on("project_trust", () => ({ trusted: "yes" }));"#,
            );
            let answer = runner.emit_project_trust("/work").await;
            let trusted = answer.map(|answer| match answer.trusted {
                TrustDecision::Yes => "yes",
                TrustDecision::No => "no",
                TrustDecision::Undecided => "undecided",
            });
            (
                json!({
                    "trusted": trusted,
                    "remember": answer.is_some_and(|answer| answer.remember),
                    "errors": runner.errors().iter().map(|error| error.message.clone()).collect::<Vec<_>>(),
                }),
                Vec::new(),
            )
        }
        ("session_shutdown", "reports_whether_any_handler_ran") => {
            let mut with_handler = ExtensionRunner::new("/work");
            add(
                &mut with_handler,
                "/ext/shutdown.ts",
                r#"api.on("session_shutdown", () => undefined);"#,
            );
            let with_handler = with_handler.emit_session_shutdown().await;
            let mut without_handler = ExtensionRunner::new("/work");
            let without_handler = without_handler.emit_session_shutdown().await;
            (
                json!({ "withHandler": with_handler, "withoutHandler": without_handler }),
                Vec::new(),
            )
        }
        ("registered_commands", "duplicate_names_are_suffixed") => {
            let mut runner = ExtensionRunner::new("/work");
            for (path, name) in [
                ("/ext/first.ts", "shared"),
                ("/ext/second.ts", "shared"),
                ("/ext/third.ts", "alone"),
            ] {
                add(
                    &mut runner,
                    path,
                    &format!(
                        "api.registerCommand({:?}, {{ description: {:?}, handler: function () {{}} }});",
                        name,
                        format!("{name} command")
                    ),
                );
            }
            let commands = runner.registered_commands();
            (
                json!({
                    "invocationNames": commands.iter().map(|command| &command.invocation_name).collect::<Vec<_>>(),
                    "names": commands.iter().map(|command| &command.name).collect::<Vec<_>>(),
                }),
                runner
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect(),
            )
        }
        _ => panic!("no runner case for {group}/{name}"),
    }
}

#[tokio::test]
async fn every_recorded_runner_decision_matches_the_original() {
    let fixture: Json = serde_json::from_str(FIXTURE).expect("the fixture is JSON");
    let cases = fixture["cases"].as_array().expect("cases is an array");
    // A fixture that failed to generate must not let this test pass vacuously.
    assert_eq!(cases.len(), 43, "the golden fixture lost cases");
    let mut groups = std::collections::BTreeMap::new();
    for case in cases {
        let group = case["group"].as_str().expect("a group");
        let name = case["name"].as_str().expect("a name");
        *groups.entry(group).or_insert(0usize) += 1;
        let (actual, errors) = run_case(group, name).await;
        assert_eq!(
            normalize_numbers(&actual),
            normalize_numbers(&case["expected"]),
            "{group}/{name}: the runner disagreed with the original"
        );
        let expected_errors: Vec<String> =
            serde_json::from_value(case["errors"].clone()).expect("errors is an array of strings");
        assert_eq!(
            errors, expected_errors,
            "{group}/{name}: the reported errors differ"
        );
    }
    assert_eq!(
        groups
            .into_iter()
            .map(|(group, count)| format!("{group}:{count}"))
            .collect::<Vec<_>>(),
        [
            "before_agent_start:2",
            "before_provider_request:4",
            "boundary:2",
            "cache_warming_decision:1",
            "context:6",
            "context_with_system:3",
            "input:5",
            "message_end:6",
            "project_trust:1",
            "registered_commands:1",
            "resources_discover:1",
            "session_before_switch:1",
            "session_shutdown:1",
            "tool_result:9",
        ]
    );
}

#[test]
fn the_reply_converter_reads_the_pi_spellings() {
    // The fixture exercises these through QuickJS. This pin records the wire names themselves so a
    // converter that quietly went back to `trust`/`endTurn` fails here too.
    assert_eq!(
        reply_from_json(
            "project_trust",
            &json!({ "trusted": "no", "remember": true })
        ),
        ExtensionReply::Trust(dpi_coding_agent::extensions::TrustAnswer::No.with_remember(true))
    );
    assert_eq!(
        reply_from_json(
            "tool_call",
            &json!({ "block": true, "reason": "no", "terminate": true })
        ),
        ExtensionReply::Block(dpi_coding_agent::extensions::ToolCallVeto {
            reason: Some("no".to_owned()),
            end_turn: true,
        })
    );
}
