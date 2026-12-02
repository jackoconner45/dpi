// The oracle for print mode and RPC mode, against the original's own wire bytes.
//
// Every expectation in `tests/fixtures/coding_agent_modes.json` was recorded by
// `tools/suites/coding_agent_modes.mjs`, which imports the real `runPrintMode`, `runRpcMode`,
// `RpcClient` and the protocol types. Nothing here invents an expectation. Where the fixture does
// not record a test's *inputs* (the print-mode fake session and the RPC command script), the inputs
// below replay the generator's own calls case by case; the outputs still come from the fixture.
//
// Comparisons are on JSON text, so member order, an omitted `undefined` and a number's spelling are
// all asserted. Generated UI ids are masked before comparison, as the generator masks them.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dpi_agent::{AgentEvent, AgentMessage};
use dpi_ai_core::JsonValue;
use dpi_coding_agent::core::agent_session::events::AgentSessionEvent;
use dpi_coding_agent::core::agent_session_runtime::ForkPosition;
use dpi_coding_agent::modes::print_mode::{
    ModeOutput, PrintHost, PrintMode, PrintModeOptions, PrintSession, RebindCallback,
    run_print_mode,
};
use dpi_coding_agent::modes::rpc::rpc_client::{
    RpcClient, RpcTransport, abort_bash_command, abort_command, abort_retry_command, bash_command,
    clear_queue_command, clone_command, compact_command, cycle_model_command,
    cycle_thinking_level_command, export_html_command, follow_up_command, fork_command,
    get_available_models_command, get_available_thinking_levels_command, get_commands_command,
    get_entries_command, get_fork_messages_command, get_last_assistant_text_command,
    get_messages_command, get_session_stats_command, get_state_command, get_tree_command,
    new_session_command, prompt_command, set_auto_compaction_command, set_auto_retry_command,
    set_follow_up_mode_command, set_model_command, set_session_name_command,
    set_steering_mode_command, set_thinking_level_command, steer_command, switch_session_command,
};
use dpi_coding_agent::modes::rpc::rpc_mode::{
    ExtensionUi, RpcHost, RpcInput, RpcSession, run_rpc_mode,
};
use dpi_coding_agent::modes::rpc::rpc_types::{
    COMMAND_TYPES, RpcCommandSource, RpcExtensionUiResponse, RpcSessionState,
};
use serde_json::{Value, json};

fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_modes.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_modes to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{key} is a string"))
}

fn cases<'a>(fixture: &'a Value, group: &str) -> &'a Vec<Value> {
    fixture
        .get(group)
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{group} is an array"))
}

fn wire(text: &str) -> JsonValue {
    JsonValue::parse(text).expect("a fixture line is JSON")
}

/// Output that keeps the raw chunks, so a caller can compare them byte for byte.
#[derive(Default)]
struct CaptureOutput {
    stdout: Mutex<Vec<String>>,
    stderr: Mutex<Vec<String>>,
}

impl CaptureOutput {
    fn stdout(&self) -> String {
        self.stdout.lock().expect("stdout lock").concat()
    }

    fn stderr(&self) -> Vec<String> {
        self.stderr.lock().expect("stderr lock").clone()
    }

    fn lines(&self) -> Vec<String> {
        self.stdout
            .lock()
            .expect("stdout lock")
            .iter()
            .flat_map(|chunk| chunk.lines().map(str::to_owned))
            .collect()
    }
}

impl ModeOutput for CaptureOutput {
    fn write(&self, chunk: &str) {
        self.stdout
            .lock()
            .expect("stdout lock")
            .push(chunk.to_owned());
    }

    fn error(&self, line: &str) {
        self.stderr
            .lock()
            .expect("stderr lock")
            .push(line.to_owned());
    }
}

fn assistant_message(
    text_block: Option<&str>,
    stop_reason: &str,
    error_message: Option<&str>,
) -> AgentMessage {
    let mut value = json!({
        "role": "assistant",
        "content": text_block.map(|text| json!([{ "type": "text", "text": text }]))
            .unwrap_or_else(|| json!([])),
        "api": "openai-responses",
        "provider": "openai",
        "model": "gpt-4o-mini",
        "usage": {
            "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
        },
        "stopReason": stop_reason,
        "timestamp": 1,
    });
    if let Some(error) = error_message {
        value["errorMessage"] = json!(error);
    }
    serde_json::from_value(value).expect("an assistant message the generator would build")
}

/// The fake session of `printModeRun`, replayed from the generator's calls by case name.
fn print_scenario(name: &str) -> (Option<JsonValue>, Vec<AgentMessage>, Vec<AgentSessionEvent>) {
    let done = || assistant_message(Some("done"), "stop", None);
    match name {
        "text_success" | "json_without_header" => (None, vec![done()], Vec::new()),
        "text_two_text_blocks" => (
            None,
            vec![assistant_message(Some("two"), "stop", None)],
            Vec::new(),
        ),
        "text_error" => (
            None,
            vec![assistant_message(None, "error", Some("provider failure"))],
            Vec::new(),
        ),
        "text_error_without_message" => (
            None,
            vec![assistant_message(None, "error", None)],
            Vec::new(),
        ),
        "text_aborted" => (
            None,
            vec![assistant_message(None, "aborted", None)],
            Vec::new(),
        ),
        "text_length" => (
            None,
            vec![assistant_message(Some("cut"), "length", None)],
            Vec::new(),
        ),
        "text_no_messages" => (None, Vec::new(), Vec::new()),
        "text_last_message_is_not_assistant" => (
            None,
            vec![
                serde_json::from_value(json!({
                    "role": "user", "content": "hi", "timestamp": 1
                }))
                .expect("a user message"),
            ],
            Vec::new(),
        ),
        "json_header_and_events" => (
            Some(wire(
                r#"{"type":"session","version":2,"id":"s1","timestamp":"T","cwd":"/tmp"}"#,
            )),
            vec![done()],
            vec![
                AgentSessionEvent::Agent {
                    event: AgentEvent::AgentStart,
                    parent_tool_call_id: None,
                },
                AgentSessionEvent::Agent {
                    event: AgentEvent::MessageStart {
                        message: serde_json::from_value(json!({
                            "role": "user", "content": "hello", "timestamp": 1
                        }))
                        .expect("a user message"),
                    },
                    parent_tool_call_id: None,
                },
                AgentSessionEvent::AgentSettled { aborted: false },
                AgentSessionEvent::QueueUpdate {
                    steering: Vec::new(),
                    follow_up: vec!["x".to_owned()],
                },
                AgentSessionEvent::ThinkingLevelChanged {
                    level: serde_json::from_value(json!("high")).expect("a thinking level"),
                },
                AgentSessionEvent::Agent {
                    event: AgentEvent::ToolExecutionStart {
                        tool_call_id: "c1".to_owned(),
                        tool_name: "echo".to_owned(),
                        args: wire(r#"{"text":"hi"}"#),
                    },
                    parent_tool_call_id: Some("p0".to_owned()),
                },
                AgentSessionEvent::BashExecutionUpdate {
                    id: None,
                    delta: "x".to_owned(),
                },
            ],
        ),
        "json_with_an_update" => {
            let partial = json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": "hi" }],
                "api": "openai-responses",
                "provider": "openai",
                "model": "gpt-4o-mini",
                "usage": {
                    "input": 3, "output": 4, "cacheRead": 5, "cacheWrite": 6, "totalTokens": 18,
                    "cost": { "input": 0.001, "output": 0.002, "cacheRead": 0, "cacheWrite": 0, "total": 0.003 }
                },
                "stopReason": "pending",
                "timestamp": 7,
            });
            let event = serde_json::from_value(json!({
                "type": "text_delta", "contentIndex": 0, "delta": "hi", "partial": partial
            }))
            .expect("an assistant message event");
            (
                None,
                vec![done()],
                vec![AgentSessionEvent::Agent {
                    event: AgentEvent::MessageUpdate {
                        message: AgentMessage::assistant(
                            serde_json::from_value(partial).expect("a partial assistant message"),
                        ),
                        assistant_message_event: event,
                    },
                    parent_tool_call_id: None,
                }],
            )
        }
        other => panic!("no print-mode scenario for {other}"),
    }
}

struct FakePrintSession {
    header: Option<JsonValue>,
    messages: Vec<AgentMessage>,
    events: Vec<AgentSessionEvent>,
    prompts: Arc<Mutex<Vec<Value>>>,
    calls: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl PrintSession for FakePrintSession {
    fn header(&self) -> Option<JsonValue> {
        self.header.clone()
    }

    fn subscribe(&self, listener: Arc<dyn Fn(&AgentSessionEvent) + Send + Sync>) {
        for event in &self.events {
            listener(event);
        }
    }

    fn messages(&self) -> Vec<AgentMessage> {
        self.messages.clone()
    }

    async fn bind_extensions(&self, mode: &'static str, actions: &'static [&'static str]) {
        self.calls.lock().expect("calls lock").push(json!({
            "boundMode": mode,
            "actions": actions,
        }));
    }

    async fn prompt(&self, message: &str, images: &[dpi_ai_core::ImageContent]) {
        self.prompts.lock().expect("prompts lock").push(json!({
            "text": message,
            "images": images.len(),
        }));
    }
}

struct FakePrintHost {
    session: Arc<dyn PrintSession>,
    calls: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl PrintHost for FakePrintHost {
    fn session(&self) -> Arc<dyn PrintSession> {
        Arc::clone(&self.session)
    }

    fn set_rebind_session(&self, callback: Option<RebindCallback<'_>>) {
        let label = if callback.is_some() {
            "rebind:set"
        } else {
            "rebind:none"
        };
        self.calls.lock().expect("calls lock").push(json!(label));
    }

    async fn dispose(&self) {
        self.calls
            .lock()
            .expect("calls lock")
            .push(json!("dispose"));
    }
}

#[tokio::test]
async fn print_mode_matches_the_original_cases() {
    let data = fixture();
    let cases = cases(&data, "printMode");
    assert_eq!(cases.len(), 11, "the suite records 11 print-mode cases");
    for case in cases {
        let name = text(case, "name");
        let options = &case["options"];
        assert_eq!(
            options["initialImages"].as_u64(),
            Some(0),
            "{name}: the suite records no image cases"
        );
        let (header, messages, events) = print_scenario(name);
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let session = Arc::new(FakePrintSession {
            header,
            messages,
            events,
            prompts: Arc::clone(&prompts),
            calls: Arc::clone(&calls),
        });
        let host = FakePrintHost {
            session,
            calls: Arc::clone(&calls),
        };
        let output = Arc::new(CaptureOutput::default());
        let options = PrintModeOptions {
            mode: match text(options, "mode") {
                "text" => PrintMode::Text,
                "json" => PrintMode::Json,
                other => panic!("unknown print mode {other}"),
            },
            messages: options["messages"]
                .as_array()
                .expect("messages is an array")
                .iter()
                .map(|value| value.as_str().expect("a string").to_owned())
                .collect(),
            initial_message: options["initialMessage"].as_str().map(str::to_owned),
            initial_images: Vec::new(),
        };

        let exit = run_print_mode(&host, options, output.clone()).await;
        assert_eq!(
            i64::from(exit),
            case["exitCode"].as_i64().expect("an exit code"),
            "exit code for {name}"
        );
        assert_eq!(output.stdout(), text(case, "stdout"), "stdout for {name}");
        assert_eq!(
            output.stderr(),
            strings(case, "stderr"),
            "stderr for {name}"
        );
        assert_eq!(
            *prompts.lock().expect("prompts lock"),
            case["prompts"].as_array().expect("prompts").clone(),
            "prompt calls for {name}"
        );
        assert_eq!(
            *calls.lock().expect("calls lock"),
            case["calls"].as_array().expect("calls").clone(),
            "runtime calls for {name}"
        );
    }
}

fn strings(value: &Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} is an array"))
        .iter()
        .map(|item| item.as_str().expect("a string").to_owned())
        .collect()
}

/// The fake session of `recordRpc`, built from the generator's fixture values.
struct FakeRpcSession {
    state: RpcSessionState,
    models: Vec<JsonValue>,
    entries: Vec<JsonValue>,
    tree: Vec<JsonValue>,
    messages: Vec<JsonValue>,
    fork_messages: Vec<JsonValue>,
}

impl FakeRpcSession {
    fn new(state: RpcSessionState) -> Self {
        let model = wire(
            r#"{"provider":"anthropic","id":"m","contextWindow":200000,"reasoning":false,"name":"M"}"#,
        );
        Self {
            state,
            models: vec![model],
            entries: Vec::new(),
            tree: Vec::new(),
            messages: Vec::new(),
            fork_messages: vec![wire(r#"{"entryId":"e1","text":"hi"}"#)],
        }
    }

    fn extension_commands(&self) -> Vec<RpcCommandSource> {
        let info =
            wire(r#"{"path":"/p/x.ts","source":"local","scope":"user","origin":"top-level"}"#);
        vec![
            RpcCommandSource {
                name: "cmd".to_owned(),
                description: Some("a command".to_owned()),
                source_info: info.clone(),
            },
            RpcCommandSource {
                name: "bare".to_owned(),
                description: None,
                source_info: info,
            },
        ]
    }
}

#[async_trait]
impl RpcSession for FakeRpcSession {
    fn state(&self) -> RpcSessionState {
        self.state.clone()
    }

    fn model_snapshot(&self) -> Vec<JsonValue> {
        self.models.clone()
    }

    fn leaf_id(&self) -> Option<String> {
        None
    }

    fn entries(&self) -> Vec<JsonValue> {
        self.entries.clone()
    }

    fn tree(&self) -> Vec<JsonValue> {
        self.tree.clone()
    }

    fn registered_commands(&self) -> Vec<RpcCommandSource> {
        self.extension_commands()
    }

    fn prompt_templates(&self) -> Vec<RpcCommandSource> {
        vec![RpcCommandSource {
            name: "template-one".to_owned(),
            description: Some("a template".to_owned()),
            source_info: wire(
                r#"{"path":"/p/x.ts","source":"local","scope":"user","origin":"top-level"}"#,
            ),
        }]
    }

    fn skills(&self) -> Vec<RpcCommandSource> {
        vec![RpcCommandSource {
            name: "skill-one".to_owned(),
            description: Some("a skill".to_owned()),
            source_info: wire(
                r#"{"path":"/p/x.ts","source":"local","scope":"user","origin":"top-level"}"#,
            ),
        }]
    }

    fn messages(&self) -> Vec<JsonValue> {
        self.messages.clone()
    }

    fn is_idle(&self) -> bool {
        true
    }

    async fn prompt(
        &self,
        _message: &str,
        _images: Option<Vec<JsonValue>>,
        _streaming_behavior: Option<&str>,
        preflight: Arc<dyn for<'a> Fn(&'a str) + Send + Sync>,
    ) -> Result<(), String> {
        preflight("started");
        Ok(())
    }

    async fn steer(
        &self,
        _message: &str,
        _images: Option<Vec<JsonValue>>,
    ) -> Result<String, String> {
        // The generator's fake object has no `steer`, so the call throws; the Rust fake reports the
        // same text as an error, which the mode turns into the same response line.
        Err("session.steer is not a function".to_owned())
    }

    async fn follow_up(
        &self,
        _message: &str,
        _images: Option<Vec<JsonValue>>,
    ) -> Result<String, String> {
        Err("session.followUp is not a function".to_owned())
    }

    async fn abort(&self) -> Result<(), String> {
        Ok(())
    }

    async fn clear_queue(&self) -> JsonValue {
        wire(r#"{"steering":[],"followUp":[]}"#)
    }

    async fn set_model(&self, _model: JsonValue) -> Result<(), String> {
        Ok(())
    }

    async fn cycle_model(&self) -> Result<Option<JsonValue>, String> {
        Ok(Some(wire(
            r#"{"model":{"provider":"anthropic","id":"m"},"thinkingLevel":"off","isScoped":false}"#,
        )))
    }

    async fn set_thinking_level(&self, _level: &str) -> Result<(), String> {
        Ok(())
    }

    fn cycle_thinking_level(&self) -> Option<String> {
        Some("high".to_owned())
    }

    fn available_thinking_levels(&self) -> Vec<String> {
        vec!["off".to_owned()]
    }

    fn set_steering_mode(&self, _mode: &str) {}

    fn set_follow_up_mode(&self, _mode: &str) {}

    async fn compact(&self, _custom_instructions: Option<&str>) -> Result<JsonValue, String> {
        Ok(wire(
            r#"{"summary":"sum","firstKeptEntryId":"e1","tokensBefore":10}"#,
        ))
    }

    fn set_auto_compaction(&self, _enabled: bool) {}

    fn set_auto_retry(&self, _enabled: bool) {}

    fn abort_retry(&self) {}

    async fn execute_bash(
        &self,
        _command: &str,
        _id: Option<&str>,
        _exclude_from_context: bool,
    ) -> Result<JsonValue, String> {
        Ok(wire(
            r#"{"output":"out","exitCode":0,"cancelled":false,"truncated":false}"#,
        ))
    }

    fn abort_bash(&self) {}

    fn session_stats(&self) -> JsonValue {
        wire(
            r#"{"sessionId":"s1","userMessages":1,"assistantMessages":1,"toolCalls":0,"toolResults":0,"totalMessages":2,"tokens":{"input":3,"output":4,"cacheRead":0,"cacheWrite":0,"total":7},"cost":0.001}"#,
        )
    }

    async fn export_html(&self, _output_path: Option<&str>) -> Result<String, String> {
        Ok("/tmp/e.html".to_owned())
    }

    fn last_assistant_text(&self) -> Option<String> {
        Some("done".to_owned())
    }

    fn fork_messages(&self) -> Vec<JsonValue> {
        self.fork_messages.clone()
    }

    fn set_session_name(&self, _name: &str) {}
}

struct FakeRpcHost {
    session: Arc<dyn RpcSession>,
    disposed: Arc<AtomicBool>,
}

#[async_trait]
impl RpcHost for FakeRpcHost {
    fn session(&self) -> Arc<dyn RpcSession> {
        Arc::clone(&self.session)
    }

    async fn new_session(&self, _parent_session: Option<&str>) -> Result<JsonValue, String> {
        Ok(wire(r#"{"cancelled":false}"#))
    }

    async fn fork(&self, _entry_id: &str, _position: ForkPosition) -> Result<JsonValue, String> {
        Ok(wire(r#"{"text":"text","cancelled":false}"#))
    }

    async fn switch_session(&self, _session_path: &str) -> Result<JsonValue, String> {
        Ok(wire(r#"{"cancelled":false}"#))
    }

    async fn dispose(&self) {
        self.disposed.store(true, Ordering::Relaxed);
    }
}

/// A finite stand-in for stdin: a real pipe would reach EOF before the script was answered.
struct ScriptedInput(Mutex<VecDeque<String>>);

#[async_trait]
impl RpcInput for ScriptedInput {
    async fn next_line(&self) -> Option<String> {
        self.0.lock().expect("script lock").pop_front()
    }
}

fn generator_state() -> RpcSessionState {
    RpcSessionState {
        model: JsonValue::Null,
        thinking_level: "off".to_owned(),
        is_streaming: false,
        is_compacting: false,
        steering_mode: "one-at-a-time".to_owned(),
        follow_up_mode: "one-at-a-time".to_owned(),
        session_file: None,
        session_id: "s1".to_owned(),
        session_name: None,
        auto_compaction_enabled: true,
        message_count: 0,
        pending_message_count: 0,
    }
}

/// The generator's command script, whose answers are the `rpcResponses` fixture group.
const RPC_SCRIPT: &[&str] = &[
    r#"{"id":"req_1","type":"get_state"}"#,
    r#"{"id":"req_2","type":"abort"}"#,
    r#"{"id":"req_3","type":"set_thinking_level","level":"high"}"#,
    r#"{"id":"req_4","type":"set_steering_mode","mode":"all"}"#,
    r#"{"id":"req_5","type":"set_follow_up_mode","mode":"all"}"#,
    r#"{"id":"req_6","type":"set_auto_compaction","enabled":false}"#,
    r#"{"id":"req_7","type":"set_auto_retry","enabled":true}"#,
    r#"{"id":"req_8","type":"abort_retry"}"#,
    r#"{"id":"req_9","type":"abort_bash"}"#,
    r#"{"id":"req_10","type":"get_available_thinking_levels"}"#,
    r#"{"id":"req_11","type":"cycle_thinking_level"}"#,
    r#"{"id":"req_12","type":"get_available_models"}"#,
    r#"{"id":"req_13","type":"cycle_model"}"#,
    r#"{"id":"req_14","type":"clear_queue"}"#,
    r#"{"id":"req_15","type":"get_last_assistant_text"}"#,
    r#"{"id":"req_16","type":"get_fork_messages"}"#,
    r#"{"id":"req_17","type":"get_commands"}"#,
    r#"{"id":"req_18","type":"get_session_stats"}"#,
    r#"{"id":"req_19","type":"get_messages"}"#,
    r#"{"id":"req_20","type":"get_entries"}"#,
    r#"{"id":"req_21","type":"get_entries","since":"missing"}"#,
    r#"{"id":"req_22","type":"get_tree"}"#,
    r#"{"id":"req_23","type":"set_session_name","name":"  "}"#,
    r#"{"id":"req_24","type":"clone"}"#,
    r#"{"id":"req_25","type":"unknown_command"}"#,
    r#"{"id":"req_26","type":"set_model","provider":"anthropic","modelId":"m"}"#,
    r#"{"id":"req_27","type":"set_model","provider":"anthropic","modelId":"missing"}"#,
    r#"{"id":"req_28","type":"compact"}"#,
    r#"{"id":"req_29","type":"bash","command":"ls"}"#,
    r#"{"id":"req_30","type":"export_html"}"#,
    r#"{"id":"req_31","type":"switch_session","sessionPath":"/tmp/s.jsonl"}"#,
    r#"{"id":"req_32","type":"fork","entryId":"e1"}"#,
    r#"{"id":"req_33","type":"new_session"}"#,
    r#"{"id":"req_34","type":"new_session","parentSession":"/tmp/p.jsonl"}"#,
    r#"{"id":"req_35","type":"set_session_name","name":"  named  "}"#,
    r#"{"id":"req_36","type":"steer","message":"s"}"#,
    r#"{"id":"req_37","type":"follow_up","message":"f"}"#,
    r#"{"id":"req_38","type":"prompt","message":"hello"}"#,
    r#"{"type":"abort"}"#,
    "not json",
];

#[tokio::test]
async fn rpc_mode_answers_the_original_responses() {
    let data = fixture();
    let expected = cases(&data, "rpcResponses");
    assert_eq!(expected.len(), 40, "the suite records 40 responses");
    assert_eq!(RPC_SCRIPT.len(), 40, "the script has one line per response");

    let disposed = Arc::new(AtomicBool::new(false));
    let host = FakeRpcHost {
        session: Arc::new(FakeRpcSession::new(generator_state())),
        disposed: Arc::clone(&disposed),
    };
    let input = ScriptedInput(Mutex::new(
        RPC_SCRIPT.iter().map(|line| (*line).to_owned()).collect(),
    ));
    let output = Arc::new(CaptureOutput::default());
    let ui = Arc::new(ExtensionUi::new(output.clone()));
    run_rpc_mode(Arc::new(host), &input, output.clone(), ui).await;

    let actual: Vec<String> = output
        .lines()
        .into_iter()
        .filter(|line| wire(line).get("type").and_then(JsonValue::as_str) == Some("response"))
        .collect();
    assert_eq!(actual.len(), expected.len(), "every command answers once");
    for (index, (got, want)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(
            got,
            want.as_str().expect("a response line"),
            "response {index}"
        );
    }
    assert!(
        disposed.load(Ordering::Relaxed),
        "stdin EOF disposes the runtime"
    );
}

fn image() -> JsonValue {
    wire(r#"{"type":"image","mimeType":"image/png","data":"abc"}"#)
}

/// The client command literals, from the generator's `capture` calls by case name.
fn client_command(name: &str) -> dpi_ai_core::JsonObject {
    match name {
        "prompt" => prompt_command("hello", None, None),
        "prompt_images_and_behavior" => {
            prompt_command("hello", Some(vec![image()]), Some("followUp"))
        }
        "steer" => steer_command("s", Some(vec![image()])),
        "follow_up" => follow_up_command("f", None),
        "abort" => abort_command(),
        "clear_queue" => clear_queue_command(),
        "new_session" => new_session_command(None),
        "new_session_with_parent" => new_session_command(Some("parent.jsonl")),
        "get_state" => get_state_command(),
        "set_model" => set_model_command("anthropic", "m"),
        "cycle_model" => cycle_model_command(),
        "get_available_models" => get_available_models_command(),
        "set_thinking_level" => set_thinking_level_command("high"),
        "cycle_thinking_level" => cycle_thinking_level_command(),
        "get_available_thinking_levels" => get_available_thinking_levels_command(),
        "set_steering_mode" => set_steering_mode_command("all"),
        "set_follow_up_mode" => set_follow_up_mode_command("all"),
        "compact" => compact_command(None),
        "compact_with_instructions" => compact_command(Some("focus")),
        "set_auto_compaction" => set_auto_compaction_command(false),
        "set_auto_retry" => set_auto_retry_command(true),
        "abort_retry" => abort_retry_command(),
        "bash" => bash_command("ls"),
        "abort_bash" => abort_bash_command(),
        "get_session_stats" => get_session_stats_command(),
        "export_html" => export_html_command(None),
        "export_html_with_path" => export_html_command(Some("/tmp/x.html")),
        "switch_session" => switch_session_command("/tmp/s.jsonl"),
        "fork" => fork_command("e1"),
        "clone" => clone_command(),
        "get_fork_messages" => get_fork_messages_command(),
        "get_entries" => get_entries_command(None),
        "get_entries_since" => get_entries_command(Some("e1")),
        "get_tree" => get_tree_command(),
        "get_last_assistant_text" => get_last_assistant_text_command(),
        "set_session_name" => set_session_name_command("name"),
        "get_messages" => get_messages_command(),
        "get_commands" => get_commands_command(),
        other => panic!("no client case named {other}"),
    }
}

#[test]
fn rpc_client_sends_the_original_command_objects() {
    let data = fixture();
    let cases = cases(&data, "rpcCommands");
    assert_eq!(cases.len(), 38, "the suite records 38 client commands");
    for case in cases {
        let name = text(case, "name");
        let sent = case["sent"].as_array().expect("sent is an array");
        assert_eq!(sent.len(), 1, "{name}: one command per call");
        let actual = JsonValue::Object(client_command(name)).to_json_text();
        assert_eq!(
            actual,
            sent[0].as_str().expect("a JSON line"),
            "the command body for {name}"
        );
    }
}

/// Replaces a generated uuid with the marker the generator uses.
fn mask_id(line: &str) -> String {
    let marker = "\"id\":\"";
    let start = line
        .find(marker)
        .unwrap_or_else(|| panic!("an id in {line}"))
        + marker.len();
    let end = start
        + line[start..]
            .find('"')
            .unwrap_or_else(|| panic!("a closing quote in {line}"));
    assert_eq!(end - start, 36, "an id is uuid shaped");
    format!("{}<id>{}", &line[..start], &line[end..])
}

#[tokio::test]
async fn rpc_ui_requests_match_the_original_envelopes() {
    let data = fixture();
    let expected = cases(&data, "rpcUiRequests");
    assert_eq!(expected.len(), 13, "the suite records 13 UI requests");

    let output = Arc::new(CaptureOutput::default());
    let ui = ExtensionUi::new(output.clone());
    ui.notify("hello", None);
    ui.notify("warn", Some("warning"));
    ui.set_status("k", Some("text"));
    ui.set_status("k", None);
    ui.set_widget("w", Some(&["a".to_owned(), "b".to_owned()]), None);
    ui.set_widget("w", None, None);
    ui.set_widget("w", Some(&["a".to_owned()]), Some("belowEditor"));
    ui.set_title("t");
    ui.set_editor_text("body");
    let select = ui.select("pick", &["a".to_owned(), "b".to_owned()], Some(1));
    let confirm = ui.confirm("sure", "msg", Some(1));
    let input = ui.input("name", Some("placeholder"), Some(1));
    let editor = ui.editor("edit", Some("prefill"));
    let _ = tokio::join!(select, confirm, input);
    drop(editor);
    tokio::time::sleep(Duration::from_millis(20)).await;

    let actual = output.lines();
    assert_eq!(
        actual.len(),
        expected.len(),
        "every UI call writes one line"
    );
    for (index, (got, want)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(
            mask_id(got),
            want.as_str().expect("a request line"),
            "UI request {index}"
        );
    }
}

#[test]
fn rpc_extension_ui_responses_match_the_original_envelopes() {
    let data = fixture();
    let cases = cases(&data, "rpcExtensionUiResponses");
    assert_eq!(cases.len(), 3, "the suite records three UI responses");
    for case in cases {
        let expected = case.as_str().expect("a JSON line");
        let response = RpcExtensionUiResponse::parse(&wire(expected))
            .unwrap_or_else(|| panic!("{expected} is a UI response"));
        assert_eq!(
            response.to_json().to_json_text(),
            expected,
            "the wire form of {expected}"
        );
    }
    assert!(matches!(
        RpcExtensionUiResponse::parse(&wire(cases[0].as_str().expect("a string"))),
        Some(RpcExtensionUiResponse::Value { .. })
    ));
    assert!(matches!(
        RpcExtensionUiResponse::parse(&wire(cases[2].as_str().expect("a string"))),
        Some(RpcExtensionUiResponse::Cancelled { .. })
    ));
}

#[test]
fn rpc_command_types_match_the_original_union() {
    let data = fixture();
    let cases = cases(&data, "rpcCommandTypes");
    assert_eq!(cases.len(), 33, "the suite records 33 command tags");
    let expected: Vec<&str> = cases
        .iter()
        .map(|case| case.as_str().expect("a command tag"))
        .collect();
    assert_eq!(COMMAND_TYPES, expected, "the command union");
}

#[test]
fn rpc_payload_shapes_match_the_original() {
    let data = fixture();

    // The state is an input to the fake session and the expected `get_state` payload, so build it
    // from the generator's values rather than from the fixture's text.
    assert_eq!(
        generator_state().to_json().to_json_text(),
        text(&data, "rpcSessionState"),
        "the session state"
    );

    for (group, source) in [
        ("rpcSlashCommand", "extension"),
        ("rpcSlashCommandWithoutDescription", "prompt"),
    ] {
        let expected = text(&data, group);
        let parsed = wire(expected);
        let command = RpcCommandSource {
            name: parsed
                .get("name")
                .and_then(JsonValue::as_str)
                .expect("a name")
                .to_owned(),
            description: parsed
                .get("description")
                .and_then(JsonValue::as_str)
                .map(str::to_owned),
            source_info: parsed.get("sourceInfo").cloned().expect("source info"),
        };
        assert_eq!(
            command.to_json(source).to_json_text(),
            expected,
            "the {group} shape"
        );
    }
}

#[derive(Default)]
struct CaptureTransport {
    lines: Arc<Mutex<Vec<String>>>,
    stopped: Arc<AtomicBool>,
}

#[async_trait]
impl RpcTransport for CaptureTransport {
    async fn write_line(&self, line: &str) -> Result<(), String> {
        self.lines.lock().expect("lines lock").push(line.to_owned());
        Ok(())
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn rpc_client_correlates_responses_and_stops() {
    let transport = CaptureTransport::default();
    let lines = Arc::clone(&transport.lines);
    let stopped = Arc::clone(&transport.stopped);
    let client = Arc::new(RpcClient::new(transport));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let listener_seen = Arc::clone(&seen);
    let handle = client.on_event(Arc::new(move |event: &JsonValue| {
        listener_seen
            .lock()
            .expect("events lock")
            .push(event.clone());
    }));

    let responder = Arc::clone(&client);
    let task = tokio::spawn(async move {
        for _ in 0..200 {
            if let Some(line) = lines.lock().expect("lines lock").first().cloned() {
                let request = wire(&line);
                let id = request
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .expect("an id");
                responder.handle_line(&format!(
                    r#"{{"id":"{id}","type":"response","command":"get_state","success":true,"data":{{"sessionId":"s1"}}}}"#
                ));
                responder.handle_line(r#"{"type":"agent_settled","aborted":false}"#);
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("the client never wrote a request");
    });

    let data = client.get_state().await.expect("a response");
    task.await.expect("the responder ran");
    assert_eq!(
        data.get("sessionId").and_then(JsonValue::as_str),
        Some("s1"),
        "the correlated response's data"
    );
    assert!(client.stderr().is_empty(), "no error was reported");
    assert_eq!(seen.lock().expect("events lock").len(), 1, "one event");
    client.off_event(handle);

    client.set_exit_error("boom");
    let error = client.abort().await.expect_err("a dead host rejects sends");
    assert_eq!(error.message(), "boom", "the exit error");
    client.stop();
    assert!(stopped.load(Ordering::Relaxed), "stop closes the transport");
}
