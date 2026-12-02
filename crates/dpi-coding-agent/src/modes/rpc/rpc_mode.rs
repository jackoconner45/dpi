// RPC mode: JSON commands in, events and responses out.
//
// `modes/rpc/rpc-mode.ts`, driven by the same protocol the TypeScript client speaks. The original
// is an event loop over stdin; here the loop pulls lines from [`RpcInput`], so a pipe, a file or a
// test's script are all the same thing.
//
// ## Which line answers when
//
// The original reads a line and calls `void handleInputLine(line)`: the handler runs synchronously
// up to its first `await`, and only then does the reader take the next line. So a command that never
// waits - most of them - is answered before the next line is read, in input order, while a command
// that waits (a prompt, a shell command, a compaction) keeps running as later lines are handled.
// That second half is the point of the protocol: `abort_bash` has to reach a `bash` still running.
//
// [`run_rpc_mode`] reproduces both halves by polling each line's future once and moving it into the
// set only when it is still pending.
//
// Every command answers with one envelope, except `prompt`, whose answer is emitted by its preflight
// callback, and an extension UI response, which is a correlation message rather than a command.
//
// Signals, `process.exit` and stdout backpressure stay with the host; the mode owns the ordering and
// the wire bytes. Disposal happens once the input ends, which is what stdin EOF means in the
// original too.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use dpi_ai_core::{JsonObject, JsonValue};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::core::agent_session_runtime::ForkPosition;
use crate::modes::print_mode::ModeOutput;
use crate::modes::rpc::jsonl::serialize_json_line;
use crate::modes::rpc::rpc_types::{
    RpcCommandSource, RpcExtensionUiRequest, RpcExtensionUiResponse, RpcSessionState, failure,
    json_objects, json_strings, success,
};

/// A dialog's pending answer, boxed so callers can hold it without naming a future type.
pub type Dialog<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// How long stdin EOF waits for the runtime to dispose before returning anyway.
///
/// The original never waits: `shutdown` disposes and then `process.exit(0)`s. The bound keeps a
/// turn that cannot settle from hanging process exit, while still giving a healthy run and the
/// credential-write settle their usual milliseconds.
pub const RPC_EOF_DISPOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// A line source, which returns `None` at end of input.
#[async_trait]
pub trait RpcInput: Send + Sync {
    /// The next JSONL record, without its newline.
    async fn next_line(&self) -> Option<String>;
}

/// The session surface the command dispatcher drives.
#[async_trait]
pub trait RpcSession: Send + Sync {
    /// The state `get_state` reports.
    fn state(&self) -> RpcSessionState;
    /// The selectable models, in catalogue order.
    fn model_snapshot(&self) -> Vec<JsonValue>;
    /// The selected transcript entry, for `clone`.
    fn leaf_id(&self) -> Option<String>;
    /// Transcript entries in append order, for `get_entries`.
    fn entries(&self) -> Vec<JsonValue>;
    /// Transcript entries as a tree, for `get_tree`.
    fn tree(&self) -> Vec<JsonValue>;
    /// Commands registered by extensions.
    fn registered_commands(&self) -> Vec<RpcCommandSource>;
    /// Prompt templates.
    fn prompt_templates(&self) -> Vec<RpcCommandSource>;
    /// Skills, whose commands are prefixed with `skill:`.
    fn skills(&self) -> Vec<RpcCommandSource>;
    /// All transcript messages.
    fn messages(&self) -> Vec<JsonValue>;
    /// Whether the agent is idle.
    fn is_idle(&self) -> bool;

    /// Sends a prompt; the preflight callback emits the authoritative response.
    async fn prompt(
        &self,
        message: &str,
        images: Option<Vec<JsonValue>>,
        streaming_behavior: Option<&str>,
        preflight: Arc<dyn for<'a> Fn(&'a str) + Send + Sync>,
    ) -> Result<(), String>;
    /// Queues an interrupt, returning its disposition.
    async fn steer(&self, message: &str, images: Option<Vec<JsonValue>>) -> Result<String, String>;
    /// Queues a follow-up, returning its disposition.
    async fn follow_up(
        &self,
        message: &str,
        images: Option<Vec<JsonValue>>,
    ) -> Result<String, String>;
    /// Aborts the current operation.
    async fn abort(&self) -> Result<(), String>;
    /// Clears both queues and returns what was in them.
    async fn clear_queue(&self) -> JsonValue;
    /// Selects a model.
    async fn set_model(&self, model: JsonValue) -> Result<(), String>;
    /// Moves to the next model.
    async fn cycle_model(&self) -> Result<Option<JsonValue>, String>;
    /// Sets the thinking level.
    async fn set_thinking_level(&self, level: &str) -> Result<(), String>;
    /// Moves to the next thinking level.
    fn cycle_thinking_level(&self) -> Option<String>;
    /// The thinking levels the current model supports.
    fn available_thinking_levels(&self) -> Vec<String>;
    /// Sets the steering queue mode.
    fn set_steering_mode(&self, mode: &str);
    /// Sets the follow-up queue mode.
    fn set_follow_up_mode(&self, mode: &str);
    /// Compacts the context.
    async fn compact(&self, custom_instructions: Option<&str>) -> Result<JsonValue, String>;
    /// Enables or disables automatic compaction.
    fn set_auto_compaction(&self, enabled: bool);
    /// Enables or disables automatic retry.
    fn set_auto_retry(&self, enabled: bool);
    /// Aborts a retry.
    fn abort_retry(&self);
    /// Runs a shell command, tagging its updates with `id` and honouring `exclude_from_context`.
    async fn execute_bash(
        &self,
        command: &str,
        id: Option<&str>,
        exclude_from_context: bool,
    ) -> Result<JsonValue, String>;
    /// Aborts a running shell command.
    fn abort_bash(&self);
    /// The session's usage numbers.
    fn session_stats(&self) -> JsonValue;
    /// Writes the session as HTML and returns the path.
    async fn export_html(&self, output_path: Option<&str>) -> Result<String, String>;
    /// The last assistant message's text.
    fn last_assistant_text(&self) -> Option<String>;
    /// User messages available as fork points.
    fn fork_messages(&self) -> Vec<JsonValue>;
    /// Sets the session's display name.
    fn set_session_name(&self, name: &str);
}

/// The runtime host, which owns session replacement and the process.
#[async_trait]
pub trait RpcHost: Send + Sync {
    /// The current session, which may change after `new_session`, `fork` or `switch_session`.
    fn session(&self) -> Arc<dyn RpcSession>;
    /// Starts a new session, optionally recording a parent.
    async fn new_session(&self, parent_session: Option<&str>) -> Result<JsonValue, String>;
    /// Forks from an entry, at `position`.
    async fn fork(&self, entry_id: &str, position: ForkPosition) -> Result<JsonValue, String>;
    /// Switches to a session file.
    async fn switch_session(&self, session_path: &str) -> Result<JsonValue, String>;
    /// Disposes the runtime once the input ends.
    async fn dispose(&self);
}

/// The pending dialogs, kept apart from the UI so a future can clean up after a timeout.
struct PendingUi(Mutex<HashMap<String, oneshot::Sender<RpcExtensionUiResponse>>>);

impl PendingUi {
    fn add(&self, id: String, sender: oneshot::Sender<RpcExtensionUiResponse>) {
        self.0.lock().expect("pending UI lock").insert(id, sender);
    }

    fn take(&self, id: &str) -> Option<oneshot::Sender<RpcExtensionUiResponse>> {
        self.0.lock().expect("pending UI lock").remove(id)
    }
}

/// The extension UI context the RPC protocol exposes to extensions.
///
/// Fire-and-forget methods write one line. Dialog methods write one line and return a future that
/// resolves when the host sends the matching `extension_ui_response`, or with the default answer
/// when its timeout expires.
pub struct ExtensionUi {
    output: Arc<dyn ModeOutput>,
    next_id: AtomicU64,
    pending: Arc<PendingUi>,
}

impl ExtensionUi {
    /// A UI context writing to `output`.
    #[must_use]
    pub fn new(output: Arc<dyn ModeOutput>) -> Self {
        Self {
            output,
            next_id: AtomicU64::new(0),
            pending: Arc::new(PendingUi(Mutex::new(HashMap::new()))),
        }
    }

    /// A UUID-shaped correlation id.
    ///
    /// shortcut: ids count up within one process; upgrade to a random generator if ids must be
    /// unguessable or unique across processes.
    fn new_id(&self) -> String {
        format!(
            "00000000-0000-4000-8000-{:012x}",
            self.next_id.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// Writes one request and registers its answer slot.
    fn request(
        &self,
        request: RpcExtensionUiRequest,
    ) -> (String, oneshot::Receiver<RpcExtensionUiResponse>) {
        let id = match &request {
            RpcExtensionUiRequest::Select { id, .. }
            | RpcExtensionUiRequest::Confirm { id, .. }
            | RpcExtensionUiRequest::Input { id, .. }
            | RpcExtensionUiRequest::Editor { id, .. }
            | RpcExtensionUiRequest::Notify { id, .. }
            | RpcExtensionUiRequest::SetStatus { id, .. }
            | RpcExtensionUiRequest::SetWidget { id, .. }
            | RpcExtensionUiRequest::SetTitle { id, .. }
            | RpcExtensionUiRequest::SetEditorText { id, .. } => id.clone(),
        };
        let (sender, receiver) = oneshot::channel();
        self.pending.add(id.clone(), sender);
        self.output.write(&serialize_json_line(&request.to_json()));
        (id, receiver)
    }

    /// Routes a host's answer to the dialog waiting for it. Returns whether one was waiting.
    pub fn resolve(&self, response: RpcExtensionUiResponse) -> bool {
        let id = match &response {
            RpcExtensionUiResponse::Value { id, .. }
            | RpcExtensionUiResponse::Confirmed { id, .. }
            | RpcExtensionUiResponse::Cancelled { id } => id.clone(),
        };
        self.pending
            .take(&id)
            .and_then(|sender| sender.send(response).ok())
            .is_some()
    }

    /// A single-choice dialog, answering `None` when cancelled or timed out.
    pub fn select(
        &self,
        title: &str,
        options: &[String],
        timeout_ms: Option<u64>,
    ) -> Dialog<Option<String>> {
        let (id, receiver) = self.request(RpcExtensionUiRequest::Select {
            id: self.new_id(),
            title: title.to_owned(),
            options: options.to_vec(),
            timeout: timeout_ms,
        });
        let pending = Arc::clone(&self.pending);
        Box::pin(
            async move { answer_value(await_dialog(&pending, id, receiver, timeout_ms).await) },
        )
    }

    /// A yes/no dialog, answering `false` when cancelled or timed out.
    pub fn confirm(&self, title: &str, message: &str, timeout_ms: Option<u64>) -> Dialog<bool> {
        let (id, receiver) = self.request(RpcExtensionUiRequest::Confirm {
            id: self.new_id(),
            title: title.to_owned(),
            message: message.to_owned(),
            timeout: timeout_ms,
        });
        let pending = Arc::clone(&self.pending);
        Box::pin(async move {
            match await_dialog(&pending, id, receiver, timeout_ms).await {
                Some(RpcExtensionUiResponse::Confirmed { confirmed, .. }) => confirmed,
                _ => false,
            }
        })
    }

    /// A free-text dialog, answering `None` when cancelled or timed out.
    pub fn input(
        &self,
        title: &str,
        placeholder: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Dialog<Option<String>> {
        let (id, receiver) = self.request(RpcExtensionUiRequest::Input {
            id: self.new_id(),
            title: title.to_owned(),
            placeholder: placeholder.map(str::to_owned),
            timeout: timeout_ms,
        });
        let pending = Arc::clone(&self.pending);
        Box::pin(
            async move { answer_value(await_dialog(&pending, id, receiver, timeout_ms).await) },
        )
    }

    /// An editor dialog; no timeout in the original, so this waits for the host's answer.
    pub fn editor(&self, title: &str, prefill: Option<&str>) -> Dialog<Option<String>> {
        let (id, receiver) = self.request(RpcExtensionUiRequest::Editor {
            id: self.new_id(),
            title: title.to_owned(),
            prefill: prefill.map(str::to_owned),
        });
        let pending = Arc::clone(&self.pending);
        Box::pin(async move { answer_value(await_dialog(&pending, id, receiver, None).await) })
    }

    /// A notification; nothing waits for an answer.
    pub fn notify(&self, message: &str, notify_type: Option<&str>) {
        self.write(RpcExtensionUiRequest::Notify {
            id: self.new_id(),
            message: message.to_owned(),
            notify_type: notify_type.map(str::to_owned),
        });
    }

    /// Sets or clears a status line.
    pub fn set_status(&self, key: &str, text: Option<&str>) {
        self.write(RpcExtensionUiRequest::SetStatus {
            id: self.new_id(),
            status_key: key.to_owned(),
            status_text: text.map(str::to_owned),
        });
    }

    /// Sets or clears a widget.
    pub fn set_widget(&self, key: &str, lines: Option<&[String]>, placement: Option<&str>) {
        self.write(RpcExtensionUiRequest::SetWidget {
            id: self.new_id(),
            widget_key: key.to_owned(),
            widget_lines: lines.map(|lines| lines.to_vec()),
            widget_placement: placement.map(str::to_owned),
        });
    }

    /// Sets the terminal title.
    pub fn set_title(&self, title: &str) {
        self.write(RpcExtensionUiRequest::SetTitle {
            id: self.new_id(),
            title: title.to_owned(),
        });
    }

    /// Sets the editor text.
    pub fn set_editor_text(&self, text: &str) {
        self.write(RpcExtensionUiRequest::SetEditorText {
            id: self.new_id(),
            text: text.to_owned(),
        });
    }

    fn write(&self, request: RpcExtensionUiRequest) {
        self.output.write(&serialize_json_line(&request.to_json()));
    }
}

/// Waits for a dialog answer, dropping the pending slot on timeout.
async fn await_dialog(
    pending: &PendingUi,
    id: String,
    receiver: oneshot::Receiver<RpcExtensionUiResponse>,
    timeout_ms: Option<u64>,
) -> Option<RpcExtensionUiResponse> {
    let answer = match timeout_ms {
        Some(milliseconds) => timeout(Duration::from_millis(milliseconds), receiver)
            .await
            .ok()
            .and_then(Result::ok),
        None => receiver.await.ok(),
    };
    if answer.is_none() {
        pending.take(&id);
    }
    answer
}

/// The string answer to a dialog, or `None` for a confirmation or cancellation.
fn answer_value(response: Option<RpcExtensionUiResponse>) -> Option<String> {
    match response {
        Some(RpcExtensionUiResponse::Value { value, .. }) => Some(value),
        _ => None,
    }
}

/// `runRpcMode`: reads commands until input ends, then disposes and returns.
///
/// Each line is polled once before the next is read. A line that finishes in that poll is answered
/// before the reader moves on, which is what the original's unawaited handler does; a line that
/// suspends joins the running set and the next line is read regardless.
///
/// ## Why the dispose wait is bounded
///
/// The original's stdin EOF runs `shutdown`, which disposes the runtime and then `process.exit(0)`s:
/// the exit never waits for the in-flight turn. A prompt parked on a stalled model stream or an
/// unanswered extension dialog never settles, so an unbounded wait for idle would never return.
/// [`RPC_EOF_DISPOSE_TIMEOUT`] bounds that wait; the lines still in flight are dropped afterwards,
/// which is what the exit does to them.
pub async fn run_rpc_mode(
    host: Arc<dyn RpcHost>,
    input: &dyn RpcInput,
    output: Arc<dyn ModeOutput>,
    ui: Arc<ExtensionUi>,
) {
    let mut running = JoinSet::new();
    while let Some(line) = input.next_line().await {
        let host = Arc::clone(&host);
        let output = Arc::clone(&output);
        let ui = Arc::clone(&ui);
        let mut one_line = Box::pin(async move {
            handle_line(&line, host.as_ref(), &output, &ui).await;
        });
        // `poll_fn` over one poll, so a finished line is answered here rather than by the runtime.
        let first =
            std::future::poll_fn(|context| Poll::Ready(one_line.as_mut().poll(context))).await;
        if first.is_pending() {
            running.spawn(one_line);
        }
        // Collect the lines that finished, so a long-lived input does not accumulate them.
        while running.try_join_next().is_some() {}
    }
    // The original's stdin EOF runs `shutdown`, which disposes the runtime and then exits the process.
    // Nothing here can exit, so the mode returns instead - but it must dispose *before* dropping the
    // lines in flight. A prompt's run lives inside its own line's future (`session.prompt` awaits the
    // whole run), so aborting that future drops the run mid-flight: the session's phase still says
    // "running", nothing will ever mark it idle again, and `dispose`'s wait for idle never returns.
    // `dispose` cancels through the session instead, which settles the run where it is, and only the
    // lines that are still parked afterwards (a bash command, a dialog answer that will never arrive)
    // are dropped - exactly what the original's `process.exit` does to them. The wait is bounded so a
    // turn that cannot settle (a stalled stream, an unanswered dialog) cannot hang the exit.
    let _ = timeout(RPC_EOF_DISPOSE_TIMEOUT, host.dispose()).await;
    running.abort_all();
    while running.join_next().await.is_some() {}
}

/// Parses and answers one stdin record.
async fn handle_line(
    line: &str,
    host: &dyn RpcHost,
    output: &Arc<dyn ModeOutput>,
    ui: &ExtensionUi,
) {
    let parsed = match JsonValue::parse(line) {
        Ok(value) => value,
        Err(error) => {
            let message = format!("Failed to parse command: {}", js_parse_error(line, &error));
            write(output, failure(None, "parse", &message));
            return;
        }
    };
    if let Some(response) = RpcExtensionUiResponse::parse(&parsed) {
        ui.resolve(response);
        return;
    }
    let Some(command) = parsed.as_object() else {
        write(
            output,
            failure(None, "undefined", "Unknown command: undefined"),
        );
        return;
    };
    let id = command.get("id").and_then(JsonValue::as_str);
    let kind = command
        .get("type")
        .and_then(JsonValue::as_str)
        .unwrap_or("undefined");
    if let Some(response) = handle_command(command, kind, id, host, output).await {
        write(output, response);
    }
}

/// V8's parse-failure wording, which the protocol carries verbatim to the client.
///
/// `serde_json` reports the same failing position with different prose; the token at that position
/// and the offending line are all the message needs.
fn js_parse_error(line: &str, error: &serde_json::Error) -> String {
    if error.to_string().starts_with("EOF") {
        return "Unexpected end of JSON input".to_owned();
    }
    let column = error.column().saturating_sub(1);
    let token = line.chars().nth(column).unwrap_or(' ');
    format!(
        "Unexpected token '{token}', \"{}\" is not valid JSON",
        line.replace('"', "\\\"")
    )
}

/// Writes one response line.
fn write(output: &Arc<dyn ModeOutput>, response: JsonValue) {
    output.write(&serialize_json_line(&response));
}

/// The `switch` over command types, with the id and command tag taken from the envelope.
async fn handle_command(
    command: &JsonObject,
    kind: &str,
    id: Option<&str>,
    host: &dyn RpcHost,
    output: &Arc<dyn ModeOutput>,
) -> Option<JsonValue> {
    let session = host.session();
    match kind {
        "prompt" => {
            let message = text(command, "message").unwrap_or_default().to_owned();
            let images = json_array(command.get("images"));
            let behavior = text(command, "streamingBehavior").map(str::to_owned);
            let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let preflight_output = Arc::clone(output);
            let preflight_id = id.map(str::to_owned);
            let preflight_called = Arc::clone(&called);
            // Written from inside the session's own preflight, which the original relies on: the
            // response precedes every event the run emits, because `_startRun` calls `onStarted`
            // before `agent.prompt`.
            let preflight: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |disposition: &str| {
                preflight_called.store(true, Ordering::Relaxed);
                let mut data = JsonObject::new();
                data.insert("disposition", disposition);
                write(
                    &preflight_output,
                    success(
                        preflight_id.as_deref(),
                        "prompt",
                        Some(JsonValue::Object(data)),
                    ),
                );
            });
            if let Err(error) = session
                .prompt(&message, images, behavior.as_deref(), preflight)
                .await
                && !called.load(Ordering::Relaxed)
            {
                write(output, failure(id, "prompt", &error));
            }
            None
        }
        "steer" => {
            let message = text(command, "message").unwrap_or_default().to_owned();
            match session
                .steer(&message, json_array(command.get("images")))
                .await
            {
                Ok(disposition) => Some(success(
                    id,
                    "steer",
                    Some(object_of("disposition", disposition)),
                )),
                Err(error) => Some(failure(id, "steer", &error)),
            }
        }
        "follow_up" => {
            let message = text(command, "message").unwrap_or_default().to_owned();
            match session
                .follow_up(&message, json_array(command.get("images")))
                .await
            {
                Ok(disposition) => Some(success(
                    id,
                    "follow_up",
                    Some(object_of("disposition", disposition)),
                )),
                Err(error) => Some(failure(id, "follow_up", &error)),
            }
        }
        "abort" => match session.abort().await {
            Ok(()) => Some(success(id, "abort", None)),
            Err(error) => Some(failure(id, "abort", &error)),
        },
        "clear_queue" => Some(success(
            id,
            "clear_queue",
            Some(session.clear_queue().await),
        )),
        "new_session" => {
            let result = host.new_session(text(command, "parentSession")).await;
            Some(match result {
                Ok(result) => success(id, "new_session", Some(result)),
                Err(error) => failure(id, "new_session", &error),
            })
        }
        "get_state" => Some(success(id, "get_state", Some(session.state().to_json()))),
        "set_model" => {
            let provider = text(command, "provider").unwrap_or_default();
            let model_id = text(command, "modelId").unwrap_or_default();
            let found = session.model_snapshot().into_iter().find(|model| {
                model.get("provider").and_then(JsonValue::as_str) == Some(provider)
                    && model.get("id").and_then(JsonValue::as_str) == Some(model_id)
            });
            match found {
                Some(model) => match session.set_model(model.clone()).await {
                    Ok(()) => Some(success(id, "set_model", Some(model))),
                    Err(error) => Some(failure(id, "set_model", &error)),
                },
                None => Some(failure(
                    id,
                    "set_model",
                    &format!("Model not found: {provider}/{model_id}"),
                )),
            }
        }
        "cycle_model" => match session.cycle_model().await {
            Ok(Some(result)) => Some(success(id, "cycle_model", Some(result))),
            // `!result` answers `null`: there was nothing to cycle to, which is not a failure.
            Ok(None) => Some(success(id, "cycle_model", Some(JsonValue::Null))),
            Err(error) => Some(failure(id, "cycle_model", &error)),
        },
        "get_available_models" => Some(success(
            id,
            "get_available_models",
            Some(object_of("models", json_objects(&session.model_snapshot()))),
        )),
        "set_thinking_level" => {
            match session
                .set_thinking_level(text(command, "level").unwrap_or_default())
                .await
            {
                Ok(()) => Some(success(id, "set_thinking_level", None)),
                Err(error) => Some(failure(id, "set_thinking_level", &error)),
            }
        }
        "cycle_thinking_level" => Some(success(
            id,
            "cycle_thinking_level",
            Some(match session.cycle_thinking_level() {
                Some(level) => object_of("level", level),
                None => JsonValue::Null,
            }),
        )),
        "get_available_thinking_levels" => Some(success(
            id,
            "get_available_thinking_levels",
            Some(object_of(
                "levels",
                json_strings(&session.available_thinking_levels()),
            )),
        )),
        "set_steering_mode" => {
            session.set_steering_mode(text(command, "mode").unwrap_or_default());
            Some(success(id, "set_steering_mode", None))
        }
        "set_follow_up_mode" => {
            session.set_follow_up_mode(text(command, "mode").unwrap_or_default());
            Some(success(id, "set_follow_up_mode", None))
        }
        "compact" => match session.compact(text(command, "customInstructions")).await {
            Ok(result) => Some(success(id, "compact", Some(result))),
            Err(error) => Some(failure(id, "compact", &error)),
        },
        "set_auto_compaction" => {
            session.set_auto_compaction(
                command.get("enabled").and_then(JsonValue::as_bool) == Some(true),
            );
            Some(success(id, "set_auto_compaction", None))
        }
        "set_auto_retry" => {
            session
                .set_auto_retry(command.get("enabled").and_then(JsonValue::as_bool) == Some(true));
            Some(success(id, "set_auto_retry", None))
        }
        "abort_retry" => {
            session.abort_retry();
            Some(success(id, "abort_retry", None))
        }
        "bash" => {
            let result = session
                .execute_bash(
                    text(command, "command").unwrap_or_default(),
                    id,
                    command
                        .get("excludeFromContext")
                        .and_then(JsonValue::as_bool)
                        == Some(true),
                )
                .await;
            Some(match result {
                Ok(result) => success(id, "bash", Some(result)),
                Err(error) => failure(id, "bash", &error),
            })
        }
        "abort_bash" => {
            session.abort_bash();
            Some(success(id, "abort_bash", None))
        }
        "get_session_stats" => Some(success(
            id,
            "get_session_stats",
            Some(session.session_stats()),
        )),
        "export_html" => {
            let result = session.export_html(text(command, "outputPath")).await;
            Some(match result {
                Ok(path) => success(id, "export_html", Some(object_of("path", path))),
                Err(error) => failure(id, "export_html", &error),
            })
        }
        "switch_session" => {
            let result = host
                .switch_session(text(command, "sessionPath").unwrap_or_default())
                .await;
            Some(match result {
                Ok(result) => success(id, "switch_session", Some(result)),
                Err(error) => failure(id, "switch_session", &error),
            })
        }
        "fork" => {
            // `fork` starts *before* the named entry: the prompt is put back in the editor, which is
            // why the entry has to be a user message.
            let result = host
                .fork(
                    text(command, "entryId").unwrap_or_default(),
                    ForkPosition::Before,
                )
                .await;
            Some(match result {
                Ok(result) => success(id, "fork", Some(result)),
                Err(error) => failure(id, "fork", &error),
            })
        }
        "clone" => match session.leaf_id() {
            Some(leaf) => {
                // `clone` starts *at* the current leaf, so any entry is a valid point.
                let result = host.fork(&leaf, ForkPosition::At).await;
                Some(match result {
                    Ok(result) => success(
                        id,
                        "clone",
                        Some(object_of(
                            "cancelled",
                            result.get("cancelled").cloned().unwrap_or(JsonValue::Null),
                        )),
                    ),
                    Err(error) => failure(id, "clone", &error),
                })
            }
            None => Some(failure(
                id,
                "clone",
                "Cannot clone session: no current entry selected",
            )),
        },
        "get_fork_messages" => Some(success(
            id,
            "get_fork_messages",
            Some(object_of(
                "messages",
                json_objects(&session.fork_messages()),
            )),
        )),
        "get_entries" => {
            let mut entries = session.entries();
            if let Some(since) = text(command, "since") {
                let Some(index) = entries
                    .iter()
                    .position(|entry| entry.get("id").and_then(JsonValue::as_str) == Some(since))
                else {
                    return Some(failure(
                        id,
                        "get_entries",
                        &format!("Entry not found: {since}"),
                    ));
                };
                entries.drain(..=index);
            }
            let mut data = JsonObject::new();
            data.insert("entries", json_objects(&entries));
            data.insert(
                "leafId",
                session.leaf_id().map_or(JsonValue::Null, JsonValue::String),
            );
            Some(success(id, "get_entries", Some(JsonValue::Object(data))))
        }
        "get_tree" => {
            let mut data = JsonObject::new();
            data.insert("tree", json_objects(&session.tree()));
            data.insert(
                "leafId",
                session.leaf_id().map_or(JsonValue::Null, JsonValue::String),
            );
            Some(success(id, "get_tree", Some(JsonValue::Object(data))))
        }
        "get_last_assistant_text" => Some(success(
            id,
            "get_last_assistant_text",
            Some(object_of(
                "text",
                session
                    .last_assistant_text()
                    .map_or(JsonValue::Null, JsonValue::String),
            )),
        )),
        "set_session_name" => {
            let name = text(command, "name").unwrap_or_default().trim();
            if name.is_empty() {
                Some(failure(
                    id,
                    "set_session_name",
                    "Session name cannot be empty",
                ))
            } else {
                session.set_session_name(name);
                Some(success(id, "set_session_name", None))
            }
        }
        "get_messages" => Some(success(
            id,
            "get_messages",
            Some(object_of("messages", json_objects(&session.messages()))),
        )),
        "get_commands" => {
            let mut commands = Vec::new();
            for source in session.registered_commands() {
                commands.push(source.to_json("extension"));
            }
            for source in session.prompt_templates() {
                commands.push(source.to_json("prompt"));
            }
            for mut source in session.skills() {
                // The original names skill commands `skill:<name>` so a prompt can invoke them.
                source.name = format!("skill:{}", source.name);
                commands.push(source.to_json("skill"));
            }
            Some(success(
                id,
                "get_commands",
                Some(object_of("commands", json_objects(&commands))),
            ))
        }
        other => Some(failure(id, other, &format!("Unknown command: {other}"))),
    }
}

/// A string member, or `None` when absent.
fn text<'a>(object: &'a JsonObject, key: &str) -> Option<&'a str> {
    object.get(key).and_then(JsonValue::as_str)
}

/// A JSON array member, or `None` when absent.
fn json_array(value: Option<&JsonValue>) -> Option<Vec<JsonValue>> {
    value
        .and_then(JsonValue::as_array)
        .map(|items| items.to_vec())
}

/// An object with one string member.
fn object_of(key: &str, value: impl Into<JsonValue>) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert(key, value);
    JsonValue::Object(object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::rpc::rpc_types::RpcSessionState;

    /// An input script: each `next_line` answers the next line, then end of input.
    struct ScriptInput {
        lines: Mutex<Vec<String>>,
    }

    impl ScriptInput {
        fn new(lines: Vec<&str>) -> Self {
            Self {
                lines: Mutex::new(lines.into_iter().rev().map(str::to_owned).collect()),
            }
        }
    }

    #[async_trait]
    impl RpcInput for ScriptInput {
        async fn next_line(&self) -> Option<String> {
            self.lines.lock().expect("script lock").pop()
        }
    }

    /// A session whose `prompt` never settles: the in-flight turn stdin EOF must not wait for.
    struct WedgedSession;

    #[async_trait]
    impl RpcSession for WedgedSession {
        fn state(&self) -> RpcSessionState {
            RpcSessionState {
                model: JsonValue::Null,
                thinking_level: String::new(),
                is_streaming: true,
                is_compacting: false,
                steering_mode: String::new(),
                follow_up_mode: String::new(),
                session_file: None,
                session_id: String::new(),
                session_name: None,
                auto_compaction_enabled: false,
                message_count: 0,
                pending_message_count: 0,
            }
        }

        fn model_snapshot(&self) -> Vec<JsonValue> {
            Vec::new()
        }

        fn leaf_id(&self) -> Option<String> {
            None
        }

        fn entries(&self) -> Vec<JsonValue> {
            Vec::new()
        }

        fn tree(&self) -> Vec<JsonValue> {
            Vec::new()
        }

        fn registered_commands(&self) -> Vec<RpcCommandSource> {
            Vec::new()
        }

        fn prompt_templates(&self) -> Vec<RpcCommandSource> {
            Vec::new()
        }

        fn skills(&self) -> Vec<RpcCommandSource> {
            Vec::new()
        }

        fn messages(&self) -> Vec<JsonValue> {
            Vec::new()
        }

        fn is_idle(&self) -> bool {
            false
        }

        async fn prompt(
            &self,
            _message: &str,
            _images: Option<Vec<JsonValue>>,
            _streaming_behavior: Option<&str>,
            preflight: Arc<dyn for<'a> Fn(&'a str) + Send + Sync>,
        ) -> Result<(), String> {
            // The response precedes the run, as in the mode's contract; the run itself stalls.
            preflight("started");
            std::future::pending().await
        }

        async fn steer(
            &self,
            _message: &str,
            _images: Option<Vec<JsonValue>>,
        ) -> Result<String, String> {
            Ok("queued".to_owned())
        }

        async fn follow_up(
            &self,
            _message: &str,
            _images: Option<Vec<JsonValue>>,
        ) -> Result<String, String> {
            Ok("queued".to_owned())
        }

        async fn abort(&self) -> Result<(), String> {
            Ok(())
        }

        async fn clear_queue(&self) -> JsonValue {
            JsonValue::Null
        }

        async fn set_model(&self, _model: JsonValue) -> Result<(), String> {
            Ok(())
        }

        async fn cycle_model(&self) -> Result<Option<JsonValue>, String> {
            Ok(None)
        }

        async fn set_thinking_level(&self, _level: &str) -> Result<(), String> {
            Ok(())
        }

        fn cycle_thinking_level(&self) -> Option<String> {
            None
        }

        fn available_thinking_levels(&self) -> Vec<String> {
            Vec::new()
        }

        fn set_steering_mode(&self, _mode: &str) {}

        fn set_follow_up_mode(&self, _mode: &str) {}

        async fn compact(&self, _custom_instructions: Option<&str>) -> Result<JsonValue, String> {
            Ok(JsonValue::Null)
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
            Ok(JsonValue::Null)
        }

        fn abort_bash(&self) {}

        fn session_stats(&self) -> JsonValue {
            JsonValue::Null
        }

        async fn export_html(&self, _output_path: Option<&str>) -> Result<String, String> {
            Ok(String::new())
        }

        fn last_assistant_text(&self) -> Option<String> {
            None
        }

        fn fork_messages(&self) -> Vec<JsonValue> {
            Vec::new()
        }

        fn set_session_name(&self, _name: &str) {}
    }

    /// A host whose dispose never returns: stdin EOF must still return.
    struct WedgedHost {
        disposed: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl RpcHost for WedgedHost {
        fn session(&self) -> Arc<dyn RpcSession> {
            Arc::new(WedgedSession)
        }

        async fn new_session(&self, _parent_session: Option<&str>) -> Result<JsonValue, String> {
            Ok(JsonValue::Null)
        }

        async fn fork(
            &self,
            _entry_id: &str,
            _position: ForkPosition,
        ) -> Result<JsonValue, String> {
            Ok(JsonValue::Null)
        }

        async fn switch_session(&self, _session_path: &str) -> Result<JsonValue, String> {
            Ok(JsonValue::Null)
        }

        async fn dispose(&self) {
            self.disposed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            std::future::pending().await
        }
    }

    struct NullOutput;

    impl ModeOutput for NullOutput {
        fn write(&self, _text: &str) {}
        fn error(&self, _text: &str) {}
    }

    /// stdin EOF with an in-flight turn returns: `dispose` is attempted, then the mode stops
    /// waiting for it instead of hanging the exit the way an unbounded wait would.
    #[tokio::test]
    async fn eof_with_an_in_flight_turn_still_returns() {
        let disposed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let host = Arc::new(WedgedHost {
            disposed: Arc::clone(&disposed),
        });
        let input = ScriptInput::new(vec![r#"{"id":"1","type":"prompt","message":"hello"}"#]);
        let output: Arc<dyn ModeOutput> = Arc::new(NullOutput);
        let ui = Arc::new(ExtensionUi::new(Arc::clone(&output)));
        timeout(
            RPC_EOF_DISPOSE_TIMEOUT + Duration::from_secs(10),
            run_rpc_mode(host, &input, output, ui),
        )
        .await
        .expect("stdin EOF returns even when the turn never settles");
        assert!(
            disposed.load(std::sync::atomic::Ordering::SeqCst),
            "dispose is attempted before the mode gives up waiting for it"
        );
    }

    /// A host whose dispose returns promptly is still awaited: the bound only cuts off a dispose
    /// that cannot finish.
    #[tokio::test]
    async fn eof_awaits_a_healthy_dispose() {
        struct HealthyHost {
            disposed: Arc<std::sync::atomic::AtomicBool>,
        }

        #[async_trait]
        impl RpcHost for HealthyHost {
            fn session(&self) -> Arc<dyn RpcSession> {
                Arc::new(WedgedSession)
            }

            async fn new_session(
                &self,
                _parent_session: Option<&str>,
            ) -> Result<JsonValue, String> {
                Ok(JsonValue::Null)
            }

            async fn fork(
                &self,
                _entry_id: &str,
                _position: ForkPosition,
            ) -> Result<JsonValue, String> {
                Ok(JsonValue::Null)
            }

            async fn switch_session(&self, _session_path: &str) -> Result<JsonValue, String> {
                Ok(JsonValue::Null)
            }

            async fn dispose(&self) {
                self.disposed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let disposed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let host = Arc::new(HealthyHost {
            disposed: Arc::clone(&disposed),
        });
        let input = ScriptInput::new(vec![]);
        let output: Arc<dyn ModeOutput> = Arc::new(NullOutput);
        let ui = Arc::new(ExtensionUi::new(Arc::clone(&output)));
        run_rpc_mode(host, &input, output, ui).await;
        assert!(
            disposed.load(std::sync::atomic::Ordering::SeqCst),
            "a healthy dispose runs before the mode returns"
        );
    }
}
