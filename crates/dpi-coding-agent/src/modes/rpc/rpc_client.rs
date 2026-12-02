// The client half of the RPC protocol: spawn a host, correlate responses, dispatch events.
//
// `modes/rpc/rpc-client.ts`. The original spawns `node dist/cli.js --mode rpc` and owns its child
// process. A Rust library cannot prescribe how the host process is launched, so [`RpcTransport`]
// owns the bytes and this module owns the protocol: the command literals, the `req_N` correlation
// ids, the pending-request map, the event listeners and the error text a caller sees.
//
// Each public method builds its command with a pure `*_command` function and sends it. Keeping the
// literals as functions is what lets the wire test compare them without a live process.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dpi_ai_core::{JsonObject, JsonValue};
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::modes::rpc::jsonl::serialize_json_line;

/// The transport the client writes requests to.
#[async_trait]
pub trait RpcTransport: Send + Sync {
    /// Writes one JSONL record.
    async fn write_line(&self, line: &str) -> Result<(), String>;
    /// Closes the transport when the client stops.
    fn stop(&self) {}
}

/// A client failure: a dead transport, a failed command or a timed-out request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcClientError(String);

impl RpcClientError {
    /// The message a caller prints.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RpcClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for RpcClientError {}

/// A listener a client dispatches event lines to.
type EventListener = Arc<dyn Fn(&JsonValue) + Send + Sync>;

/// A client for one RPC host process.
pub struct RpcClient<T: RpcTransport> {
    transport: T,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<JsonValue>>>>,
    listeners: Mutex<Vec<(u64, EventListener)>>,
    next_request: AtomicU64,
    next_listener: AtomicU64,
    stderr: Mutex<String>,
    exit_error: Mutex<Option<String>>,
}

impl<T: RpcTransport> RpcClient<T> {
    /// A client over `transport`, with no requests in flight.
    #[must_use]
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            pending: Arc::new(Mutex::new(HashMap::new())),
            listeners: Mutex::new(Vec::new()),
            next_request: AtomicU64::new(0),
            next_listener: AtomicU64::new(0),
            stderr: Mutex::new(String::new()),
            exit_error: Mutex::new(None),
        }
    }

    /// Appends stderr text, which errors quote for debugging.
    pub fn add_stderr(&self, text: &str) {
        self.stderr.lock().expect("stderr lock").push_str(text);
    }

    /// The stderr collected so far.
    #[must_use]
    pub fn stderr(&self) -> String {
        self.stderr.lock().expect("stderr lock").clone()
    }

    /// The error set by a dead process, if any.
    #[must_use]
    pub fn exit_error(&self) -> Option<String> {
        self.exit_error.lock().expect("exit error lock").clone()
    }

    /// Records a fatal process error and rejects everything waiting on it.
    pub fn set_exit_error(&self, message: impl Into<String>) {
        let message = message.into();
        self.reject_pending(&message);
        *self.exit_error.lock().expect("exit error lock") = Some(message);
    }

    /// Subscribes to event lines, returning a handle for [`Self::off_event`].
    pub fn on_event(&self, listener: EventListener) -> u64 {
        let handle = self.next_listener.fetch_add(1, Ordering::Relaxed) + 1;
        self.listeners
            .lock()
            .expect("listeners lock")
            .push((handle, listener));
        handle
    }

    /// Removes a listener, so a listener that unsubscribes during dispatch does not affect later ones.
    pub fn off_event(&self, handle: u64) {
        self.listeners
            .lock()
            .expect("listeners lock")
            .retain(|(id, _)| *id != handle);
    }

    /// Routes one stdout record: resolve a pending request or dispatch it as an event.
    pub fn handle_line(&self, line: &str) {
        let Ok(value) = JsonValue::parse(line) else {
            return;
        };
        if value.get("type").and_then(JsonValue::as_str) == Some("response") {
            if let Some(id) = value.get("id").and_then(JsonValue::as_str) {
                if let Some(sender) = self.pending.lock().expect("pending lock").remove(id) {
                    let _ = sender.send(value);
                    return;
                }
            }
        }
        let listeners: Vec<_> = self
            .listeners
            .lock()
            .expect("listeners lock")
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(&value);
        }
    }

    /// Rejects all pending requests, e.g. when the host process dies.
    pub fn reject_pending(&self, message: &str) {
        let pending = std::mem::take(&mut *self.pending.lock().expect("pending lock"));
        for (_, sender) in pending {
            let _ = sender.send(JsonValue::Object({
                let mut object = JsonObject::new();
                object.insert("type", "response");
                object.insert("success", false);
                object.insert("error", message);
                object
            }));
        }
    }

    /// Stops the transport and clears the protocol state.
    pub fn stop(&self) {
        self.transport.stop();
        self.reject_pending("Client stopped");
    }

    /// Sends one command body with a correlation id and waits for its response.
    async fn send(&self, body: JsonObject) -> Result<JsonValue, RpcClientError> {
        if let Some(error) = self.exit_error() {
            return Err(RpcClientError(error));
        }
        let id = format!(
            "req_{}",
            self.next_request.fetch_add(1, Ordering::Relaxed) + 1
        );
        let mut full = body;
        full.insert("id", id.clone());
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending lock")
            .insert(id.clone(), sender);
        if let Err(error) = self
            .transport
            .write_line(&serialize_json_line(&JsonValue::Object(full)))
            .await
        {
            self.pending.lock().expect("pending lock").remove(&id);
            return Err(RpcClientError(error));
        }
        let response = timeout(Duration::from_secs(30), receiver)
            .await
            .map_err(|_| {
                RpcClientError(format!(
                    "Timeout waiting for response to {id}. Stderr: {}",
                    self.stderr()
                ))
            })?
            .map_err(|_| {
                RpcClientError(format!("Agent process exited. Stderr: {}", self.stderr()))
            })?;
        data_of(response)
    }

    /// Sends a prompt and returns its disposition.
    pub async fn prompt(
        &self,
        message: &str,
        images: Option<Vec<JsonValue>>,
        streaming_behavior: Option<&str>,
    ) -> Result<JsonValue, RpcClientError> {
        self.send(prompt_command(message, images, streaming_behavior))
            .await
    }

    /// Queues a steering message.
    pub async fn steer(
        &self,
        message: &str,
        images: Option<Vec<JsonValue>>,
    ) -> Result<JsonValue, RpcClientError> {
        self.send(steer_command(message, images)).await
    }

    /// Queues a follow-up message.
    pub async fn follow_up(
        &self,
        message: &str,
        images: Option<Vec<JsonValue>>,
    ) -> Result<JsonValue, RpcClientError> {
        self.send(follow_up_command(message, images)).await
    }

    /// Aborts the current operation.
    pub async fn abort(&self) -> Result<JsonValue, RpcClientError> {
        self.send(abort_command()).await
    }

    /// Clears the queues.
    pub async fn clear_queue(&self) -> Result<JsonValue, RpcClientError> {
        self.send(clear_queue_command()).await
    }

    /// Starts a new session.
    pub async fn new_session(
        &self,
        parent_session: Option<&str>,
    ) -> Result<JsonValue, RpcClientError> {
        self.send(new_session_command(parent_session)).await
    }

    /// Reads the session state.
    pub async fn get_state(&self) -> Result<JsonValue, RpcClientError> {
        self.send(get_state_command()).await
    }

    /// Selects a model by provider and id.
    pub async fn set_model(
        &self,
        provider: &str,
        model_id: &str,
    ) -> Result<JsonValue, RpcClientError> {
        self.send(set_model_command(provider, model_id)).await
    }

    /// Cycles to the next model.
    pub async fn cycle_model(&self) -> Result<JsonValue, RpcClientError> {
        self.send(cycle_model_command()).await
    }

    /// Lists the available models.
    pub async fn get_available_models(&self) -> Result<JsonValue, RpcClientError> {
        self.send(get_available_models_command()).await
    }

    /// Sets the thinking level.
    pub async fn set_thinking_level(&self, level: &str) -> Result<JsonValue, RpcClientError> {
        self.send(set_thinking_level_command(level)).await
    }

    /// Cycles the thinking level.
    pub async fn cycle_thinking_level(&self) -> Result<JsonValue, RpcClientError> {
        self.send(cycle_thinking_level_command()).await
    }

    /// Lists the available thinking levels.
    pub async fn get_available_thinking_levels(&self) -> Result<JsonValue, RpcClientError> {
        self.send(get_available_thinking_levels_command()).await
    }

    /// Sets the steering queue mode.
    pub async fn set_steering_mode(&self, mode: &str) -> Result<JsonValue, RpcClientError> {
        self.send(set_steering_mode_command(mode)).await
    }

    /// Sets the follow-up queue mode.
    pub async fn set_follow_up_mode(&self, mode: &str) -> Result<JsonValue, RpcClientError> {
        self.send(set_follow_up_mode_command(mode)).await
    }

    /// Compacts the context.
    pub async fn compact(
        &self,
        custom_instructions: Option<&str>,
    ) -> Result<JsonValue, RpcClientError> {
        self.send(compact_command(custom_instructions)).await
    }

    /// Enables or disables automatic compaction.
    pub async fn set_auto_compaction(&self, enabled: bool) -> Result<JsonValue, RpcClientError> {
        self.send(set_auto_compaction_command(enabled)).await
    }

    /// Enables or disables automatic retry.
    pub async fn set_auto_retry(&self, enabled: bool) -> Result<JsonValue, RpcClientError> {
        self.send(set_auto_retry_command(enabled)).await
    }

    /// Aborts an in-progress retry.
    pub async fn abort_retry(&self) -> Result<JsonValue, RpcClientError> {
        self.send(abort_retry_command()).await
    }

    /// Runs a shell command.
    pub async fn bash(&self, command: &str) -> Result<JsonValue, RpcClientError> {
        self.send(bash_command(command)).await
    }

    /// Aborts a running shell command.
    pub async fn abort_bash(&self) -> Result<JsonValue, RpcClientError> {
        self.send(abort_bash_command()).await
    }

    /// Reads the session statistics.
    pub async fn get_session_stats(&self) -> Result<JsonValue, RpcClientError> {
        self.send(get_session_stats_command()).await
    }

    /// Exports the session to HTML.
    pub async fn export_html(
        &self,
        output_path: Option<&str>,
    ) -> Result<JsonValue, RpcClientError> {
        self.send(export_html_command(output_path)).await
    }

    /// Switches to a session file.
    pub async fn switch_session(&self, session_path: &str) -> Result<JsonValue, RpcClientError> {
        self.send(switch_session_command(session_path)).await
    }

    /// Forks from an entry.
    pub async fn fork(&self, entry_id: &str) -> Result<JsonValue, RpcClientError> {
        self.send(fork_command(entry_id)).await
    }

    /// Clones the active branch.
    pub async fn clone(&self) -> Result<JsonValue, RpcClientError> {
        self.send(clone_command()).await
    }

    /// Lists the user messages available as fork points.
    pub async fn get_fork_messages(&self) -> Result<JsonValue, RpcClientError> {
        self.send(get_fork_messages_command()).await
    }

    /// Lists the transcript entries after `since`.
    pub async fn get_entries(&self, since: Option<&str>) -> Result<JsonValue, RpcClientError> {
        self.send(get_entries_command(since)).await
    }

    /// Reads the transcript tree.
    pub async fn get_tree(&self) -> Result<JsonValue, RpcClientError> {
        self.send(get_tree_command()).await
    }

    /// Reads the last assistant message's text.
    pub async fn get_last_assistant_text(&self) -> Result<JsonValue, RpcClientError> {
        self.send(get_last_assistant_text_command()).await
    }

    /// Sets the session's display name.
    pub async fn set_session_name(&self, name: &str) -> Result<JsonValue, RpcClientError> {
        self.send(set_session_name_command(name)).await
    }

    /// Reads every transcript message.
    pub async fn get_messages(&self) -> Result<JsonValue, RpcClientError> {
        self.send(get_messages_command()).await
    }

    /// Lists the commands invocable through a prompt.
    pub async fn get_commands(&self) -> Result<JsonValue, RpcClientError> {
        self.send(get_commands_command()).await
    }
}

/// A command object with its `type` member first, the way the client's literals are written.
fn body(command: &str) -> JsonObject {
    let mut object = JsonObject::new();
    object.insert("type", command);
    object
}

/// `{ type: "prompt", message, images?, streamingBehavior? }`.
#[must_use]
pub fn prompt_command(
    message: &str,
    images: Option<Vec<JsonValue>>,
    streaming_behavior: Option<&str>,
) -> JsonObject {
    let mut object = body("prompt");
    object.insert("message", message);
    if let Some(images) = images {
        object.insert("images", JsonValue::Array(images));
    }
    if let Some(behavior) = streaming_behavior {
        object.insert("streamingBehavior", behavior);
    }
    object
}

/// `{ type: "steer", message, images? }`.
#[must_use]
pub fn steer_command(message: &str, images: Option<Vec<JsonValue>>) -> JsonObject {
    let mut object = body("steer");
    object.insert("message", message);
    if let Some(images) = images {
        object.insert("images", JsonValue::Array(images));
    }
    object
}

/// `{ type: "follow_up", message, images? }`.
#[must_use]
pub fn follow_up_command(message: &str, images: Option<Vec<JsonValue>>) -> JsonObject {
    let mut object = body("follow_up");
    object.insert("message", message);
    if let Some(images) = images {
        object.insert("images", JsonValue::Array(images));
    }
    object
}

/// `{ type: "abort" }`.
#[must_use]
pub fn abort_command() -> JsonObject {
    body("abort")
}

/// `{ type: "clear_queue" }`.
#[must_use]
pub fn clear_queue_command() -> JsonObject {
    body("clear_queue")
}

/// `{ type: "new_session", parentSession? }`.
#[must_use]
pub fn new_session_command(parent_session: Option<&str>) -> JsonObject {
    let mut object = body("new_session");
    if let Some(parent) = parent_session {
        object.insert("parentSession", parent);
    }
    object
}

/// `{ type: "get_state" }`.
#[must_use]
pub fn get_state_command() -> JsonObject {
    body("get_state")
}

/// `{ type: "set_model", provider, modelId }`.
#[must_use]
pub fn set_model_command(provider: &str, model_id: &str) -> JsonObject {
    let mut object = body("set_model");
    object.insert("provider", provider);
    object.insert("modelId", model_id);
    object
}

/// `{ type: "cycle_model" }`.
#[must_use]
pub fn cycle_model_command() -> JsonObject {
    body("cycle_model")
}

/// `{ type: "get_available_models" }`.
#[must_use]
pub fn get_available_models_command() -> JsonObject {
    body("get_available_models")
}

/// `{ type: "set_thinking_level", level }`.
#[must_use]
pub fn set_thinking_level_command(level: &str) -> JsonObject {
    let mut object = body("set_thinking_level");
    object.insert("level", level);
    object
}

/// `{ type: "cycle_thinking_level" }`.
#[must_use]
pub fn cycle_thinking_level_command() -> JsonObject {
    body("cycle_thinking_level")
}

/// `{ type: "get_available_thinking_levels" }`.
#[must_use]
pub fn get_available_thinking_levels_command() -> JsonObject {
    body("get_available_thinking_levels")
}

/// `{ type: "set_steering_mode", mode }`.
#[must_use]
pub fn set_steering_mode_command(mode: &str) -> JsonObject {
    let mut object = body("set_steering_mode");
    object.insert("mode", mode);
    object
}

/// `{ type: "set_follow_up_mode", mode }`.
#[must_use]
pub fn set_follow_up_mode_command(mode: &str) -> JsonObject {
    let mut object = body("set_follow_up_mode");
    object.insert("mode", mode);
    object
}

/// `{ type: "compact", customInstructions? }`.
#[must_use]
pub fn compact_command(custom_instructions: Option<&str>) -> JsonObject {
    let mut object = body("compact");
    if let Some(instructions) = custom_instructions {
        object.insert("customInstructions", instructions);
    }
    object
}

/// `{ type: "set_auto_compaction", enabled }`.
#[must_use]
pub fn set_auto_compaction_command(enabled: bool) -> JsonObject {
    let mut object = body("set_auto_compaction");
    object.insert("enabled", enabled);
    object
}

/// `{ type: "set_auto_retry", enabled }`.
#[must_use]
pub fn set_auto_retry_command(enabled: bool) -> JsonObject {
    let mut object = body("set_auto_retry");
    object.insert("enabled", enabled);
    object
}

/// `{ type: "abort_retry" }`.
#[must_use]
pub fn abort_retry_command() -> JsonObject {
    body("abort_retry")
}

/// `{ type: "bash", command }`.
#[must_use]
pub fn bash_command(command: &str) -> JsonObject {
    let mut object = body("bash");
    object.insert("command", command);
    object
}

/// `{ type: "abort_bash" }`.
#[must_use]
pub fn abort_bash_command() -> JsonObject {
    body("abort_bash")
}

/// `{ type: "get_session_stats" }`.
#[must_use]
pub fn get_session_stats_command() -> JsonObject {
    body("get_session_stats")
}

/// `{ type: "export_html", outputPath? }`.
#[must_use]
pub fn export_html_command(output_path: Option<&str>) -> JsonObject {
    let mut object = body("export_html");
    if let Some(path) = output_path {
        object.insert("outputPath", path);
    }
    object
}

/// `{ type: "switch_session", sessionPath }`.
#[must_use]
pub fn switch_session_command(session_path: &str) -> JsonObject {
    let mut object = body("switch_session");
    object.insert("sessionPath", session_path);
    object
}

/// `{ type: "fork", entryId }`.
#[must_use]
pub fn fork_command(entry_id: &str) -> JsonObject {
    let mut object = body("fork");
    object.insert("entryId", entry_id);
    object
}

/// `{ type: "clone" }`.
#[must_use]
pub fn clone_command() -> JsonObject {
    body("clone")
}

/// `{ type: "get_fork_messages" }`.
#[must_use]
pub fn get_fork_messages_command() -> JsonObject {
    body("get_fork_messages")
}

/// `{ type: "get_entries", since? }`.
#[must_use]
pub fn get_entries_command(since: Option<&str>) -> JsonObject {
    let mut object = body("get_entries");
    if let Some(since) = since {
        object.insert("since", since);
    }
    object
}

/// `{ type: "get_tree" }`.
#[must_use]
pub fn get_tree_command() -> JsonObject {
    body("get_tree")
}

/// `{ type: "get_last_assistant_text" }`.
#[must_use]
pub fn get_last_assistant_text_command() -> JsonObject {
    body("get_last_assistant_text")
}

/// `{ type: "set_session_name", name }`.
#[must_use]
pub fn set_session_name_command(name: &str) -> JsonObject {
    let mut object = body("set_session_name");
    object.insert("name", name);
    object
}

/// `{ type: "get_messages" }`.
#[must_use]
pub fn get_messages_command() -> JsonObject {
    body("get_messages")
}

/// `{ type: "get_commands" }`.
#[must_use]
pub fn get_commands_command() -> JsonObject {
    body("get_commands")
}

/// The `data` of a success response, or the error text as a client error.
fn data_of(response: JsonValue) -> Result<JsonValue, RpcClientError> {
    if response.get("success").and_then(JsonValue::as_bool) == Some(false) {
        return Err(RpcClientError(
            response
                .get("error")
                .and_then(JsonValue::as_str)
                .unwrap_or("command failed")
                .to_owned(),
        ));
    }
    Ok(response.get("data").cloned().unwrap_or(JsonValue::Null))
}
