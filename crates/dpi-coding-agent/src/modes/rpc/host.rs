// The RPC mode host: a live session behind `run_rpc_mode`'s seams.
//
// The original's `runRpcMode` drives a `CreateAgentSessionRuntimeResult` from stdin. Here the input is
// an [`RpcInput`] so stdin, a pipe and a test's script are the same thing, and the session surface is
// the ported runtime: [`LiveSession`] delegates to [`AgentSession`], [`LiveHost`] owns session
// replacement, and [`EventSink`] carries the session's events onto the wire.
//
// ## Where a prompt's answer comes from
//
// `session.prompt` in this port awaits the whole run, so the mode's own `prompt` handler stays pending
// for the length of the turn. The answer itself is written from inside the session's preflight
// callback: the session calls it at the exact point the original's `_startRun` calls `onStarted` -
// after the run's messages are prepared and before `agent.prompt` emits the first event - so the
// response reaches the wire ahead of the events it started with no hold and no relay task in between.
// A refusal before that point is the `Err` the mode turns into a failure envelope.
//
// ## What a refusal costs
//
// Every command that can fail answers `Result`: a refusal becomes the original's failure envelope
// (`success: false` plus the error text), which is what the outer `catch` in `handleInputLine`
// produces for the original's throwing calls. The error text is the ported runtime's own `Display`,
// which for the replacement failures is the original's message verbatim.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai_core::{ImageContent, JsonObject, JsonValue, Model, ModelThinkingLevel};

use crate::core::agent_session::config::{
    CycleDirection, InputSource, ModelMutationOptions, PromptDisposition, PromptOptions,
    QueuedInputDisposition, StreamingBehavior,
};
use crate::core::agent_session::events::AgentSessionEvent;
use crate::core::agent_session::seams::SessionStore;
use crate::core::agent_session::{AgentSession, Subscription};
use crate::core::agent_session_runtime::{
    AgentSessionRuntime, ForkOutcome, ForkPosition, SwitchOutcome,
};
use crate::core::agent_session_services::DiagnosticLevel;
use crate::modes::diagnostics_stderr::{
    ColorSupport, RuntimeDiagnostic, RuntimeDiagnosticKind, format_diagnostic,
};
use crate::modes::json_event::to_json_session_event;
use crate::modes::print_mode::ModeOutput;
use crate::modes::rpc::jsonl::serialize_json_line;
use crate::modes::rpc::rpc_mode::{ExtensionUi, RpcHost, RpcInput, RpcSession, run_rpc_mode};
use crate::modes::rpc::rpc_types::{RpcCommandSource, RpcSessionState};

mod bash;
mod transcript;

/// Reads JSONL records from stdin, one line at a time.
///
/// The blocking read happens on its own thread, which hands finished lines to the async loop. It has
/// to: the CLI builds a current-thread runtime (`cli/entry.rs`), so a `read_line` awaited inside the
/// loop would park the only thread, and every line still in flight - a prompt, a shell command -
/// would stall until the next record arrived. The original's `node:readline` never blocks its event
/// loop, so the thread is what makes the two behave the same. The thread ends at stdin EOF, which
/// closes the channel and is the loop's end of input.
pub struct StdinInput {
    lines: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<String>>,
}

impl StdinInput {
    /// Starts reading stdin on a helper thread.
    ///
    /// A thread that cannot start is reported on stderr: the loop would otherwise see end of input
    /// and report success as though the client had closed the pipe.
    #[must_use]
    pub fn new() -> Self {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let started = std::thread::Builder::new()
            .name("dpi-rpc-stdin".to_owned())
            .spawn(move || {
                use std::io::BufRead;
                for line in std::io::stdin().lock().lines() {
                    let Ok(line) = line else { return };
                    if sender.send(line).is_err() {
                        return;
                    }
                }
            });
        if let Err(error) = started {
            eprintln!("cannot start the RPC input reader: {error}");
        }
        Self {
            lines: tokio::sync::Mutex::new(receiver),
        }
    }
}

impl Default for StdinInput {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl RpcInput for StdinInput {
    async fn next_line(&self) -> Option<String> {
        self.lines.lock().await.recv().await
    }
}

/// Runs RPC mode over a live runtime and answers the process exit code.
pub async fn run(runtime: Arc<AgentSessionRuntime>) -> i32 {
    let input: Arc<dyn RpcInput> = Arc::new(StdinInput::new());
    let output: Arc<dyn ModeOutput> = Arc::new(crate::modes::print_mode::StdioOutput);
    run_with(runtime, input, output).await
}

/// Runs RPC mode over a caller-supplied input and output, which is what a test records.
///
/// Returns `0` once the input ends: the original disposes the runtime and then `process.exit(0)`s, and
/// a host that failed to dispose would leave the exit code to the caller.
pub async fn run_with(
    runtime: Arc<AgentSessionRuntime>,
    input: Arc<dyn RpcInput>,
    output: Arc<dyn ModeOutput>,
) -> i32 {
    let sink = Arc::new(EventSink::new(Arc::clone(&output)));
    let initial = Arc::new(LiveSession::attach(runtime.session(), Arc::clone(&sink)));
    let host = Arc::new(LiveHost {
        runtime: Arc::clone(&runtime),
        output: Arc::clone(&output),
        sink,
        current: Mutex::new(initial),
    });
    // A replacement rebuilds the session, so the subscription must move with it. The callback holds a
    // weak host: the runtime is owned by the host, and a strong handle here would keep both alive.
    let weak = Arc::downgrade(&host);
    runtime.set_rebind_session(Some(Arc::new(move |session: &AgentSession| {
        if let Some(host) = weak.upgrade() {
            host.rebind(session.clone());
        }
    })));
    let ui = Arc::new(ExtensionUi::new(Arc::clone(&output)));
    let host: Arc<dyn RpcHost> = host;
    run_rpc_mode(host, input.as_ref(), Arc::clone(&output), ui).await;
    0
}

/// The output path for session events.
struct EventSink {
    output: Arc<dyn ModeOutput>,
    /// Set once stdin has ended, because the original's `process.exit(0)` means nothing it emits
    /// afterwards reaches the client.
    closed: std::sync::atomic::AtomicBool,
}

impl EventSink {
    /// A sink writing to `output`.
    fn new(output: Arc<dyn ModeOutput>) -> Self {
        Self {
            output,
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Stops publishing. Called when stdin ends, before the runtime is disposed.
    ///
    /// `dispose` aborts the in-flight turn, and the abort emits `message_end`, `turn_end`,
    /// `agent_end` and `agent_settled` through the subscription. The original runs the same abort,
    /// but then `process.exit(0)`s before those lines can be written, so a mid-turn EOF leaves the
    /// client with the events it already had and no aborted turn. A Rust process that cannot exit
    /// has to drop them instead.
    fn close(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Writes one event.
    fn publish(&self, event: &AgentSessionEvent) {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let line = match to_json_session_event(event) {
            Ok(value) => serialize_json_line(&value),
            // `toJsonEvent` throws on an event it cannot project, and the original's subscriber has no
            // catch: an unprojectable event is a bug, not a protocol value, so it is reported and skipped.
            Err(error) => {
                self.output
                    .error(&format!("Failed to serialize session event: {error}"));
                return;
            }
        };
        self.output.write(&line);
    }
}

/// The runtime host: the current session, and the four ways to replace it.
struct LiveHost {
    runtime: Arc<AgentSessionRuntime>,
    output: Arc<dyn ModeOutput>,
    sink: Arc<EventSink>,
    current: Mutex<Arc<LiveSession>>,
}

impl LiveHost {
    /// Puts `session` in place as the current one, with its own event subscription.
    fn rebind(&self, session: AgentSession) {
        let next = Arc::new(LiveSession::attach(session, Arc::clone(&self.sink)));
        *self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
        // The original writes the replacement's diagnostics after the rebind, on stderr because
        // stdout carries the protocol.
        for diagnostic in self.runtime.take_unreported_diagnostics() {
            let rendered = RuntimeDiagnostic {
                kind: match diagnostic.level {
                    DiagnosticLevel::Info => RuntimeDiagnosticKind::Info,
                    DiagnosticLevel::Warning => RuntimeDiagnosticKind::Warning,
                    DiagnosticLevel::Error => RuntimeDiagnosticKind::Error,
                },
                message: diagnostic.message,
            };
            self.output
                .error(&format_diagnostic(&rendered, ColorSupport::None));
        }
    }
}

#[async_trait]
impl RpcHost for LiveHost {
    fn session(&self) -> Arc<dyn RpcSession> {
        let current = self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(&current) as Arc<dyn RpcSession>
    }

    async fn new_session(&self, parent_session: Option<&str>) -> Result<JsonValue, String> {
        // `parent_session` is passed through even though the ported runtime records it on the new
        // session's header only once `newSession`'s setup step exists.
        self.runtime
            .new_session(parent_session)
            .await
            .map(switch_result)
            .map_err(|error| error.to_string())
    }

    async fn fork(&self, entry_id: &str, position: ForkPosition) -> Result<JsonValue, String> {
        self.runtime
            .fork(entry_id, position)
            .await
            .map(|outcome| fork_result(&outcome))
            .map_err(|error| error.to_string())
    }

    async fn switch_session(&self, session_path: &str) -> Result<JsonValue, String> {
        self.runtime
            .switch_session(session_path, None)
            .await
            .map(switch_result)
            .map_err(|error| error.to_string())
    }

    async fn dispose(&self) {
        // Before the runtime is disposed, which aborts the in-flight turn: the original never
        // publishes the events of that abort (it exits too soon), so neither does this.
        self.sink.close();
        self.runtime.dispose().await;
    }
}

/// `{ cancelled }`: the answer for a replacement that can be vetoed.
fn switch_result(outcome: SwitchOutcome) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("cancelled", outcome.cancelled());
    JsonValue::Object(object)
}

/// `{ text?, cancelled }`, in the member order the original writes.
fn fork_result(outcome: &ForkOutcome) -> JsonValue {
    let mut object = JsonObject::new();
    if let Some(text) = &outcome.selected_text {
        object.insert("text", text.clone());
    }
    object.insert("cancelled", outcome.cancelled);
    JsonValue::Object(object)
}

/// One live session, as the command dispatcher sees it.
struct LiveSession {
    session: AgentSession,
    /// The event subscription. Never read; dropping it unsubscribes, which is exactly what a
    /// replaced session must do.
    #[allow(dead_code)]
    subscription: Subscription,
}

impl LiveSession {
    /// Wraps `session` and subscribes it to `sink`.
    fn attach(session: AgentSession, sink: Arc<EventSink>) -> Self {
        let listener = Arc::clone(&sink);
        let subscription = session.subscribe(move |event| listener.publish(event));
        Self {
            session,
            subscription,
        }
    }
}

/// The wire name of a prompt disposition.
fn disposition_name(disposition: PromptDisposition) -> &'static str {
    match disposition {
        PromptDisposition::Handled => "handled",
        PromptDisposition::Queued => "queued",
        PromptDisposition::Started => "started",
    }
}

/// The wire name of a queued input's disposition.
fn queued_disposition_name(disposition: QueuedInputDisposition) -> &'static str {
    match disposition {
        QueuedInputDisposition::Handled => "handled",
        QueuedInputDisposition::Queued => "queued",
    }
}

/// The wire spelling of a queue mode.
fn queue_mode_name(mode: dpi_agent::QueueMode) -> &'static str {
    match mode {
        dpi_agent::QueueMode::All => "all",
        dpi_agent::QueueMode::OneAtATime => "one-at-a-time",
    }
}

/// A queue mode from its wire spelling, or `None` when the name is not one.
fn parse_queue_mode(name: &str) -> Option<dpi_agent::QueueMode> {
    match name {
        "all" => Some(dpi_agent::QueueMode::All),
        "one-at-a-time" => Some(dpi_agent::QueueMode::OneAtATime),
        _ => None,
    }
}

/// A streaming behavior from its wire spelling, or `None` when the name is not one.
fn parse_streaming_behavior(name: &str) -> Option<StreamingBehavior> {
    match name {
        "steer" => Some(StreamingBehavior::Steer),
        "followUp" => Some(StreamingBehavior::FollowUp),
        _ => None,
    }
}

/// A thinking level from its wire spelling.
fn parse_thinking_level(name: &str) -> Result<ModelThinkingLevel, String> {
    serde_json::from_str::<ModelThinkingLevel>(&format!("\"{name}\""))
        .map_err(|_| format!("Unknown thinking level: {name}"))
}

/// Image attachments from a command's `images` member.
///
/// Command members are wire input, so a shape this crate cannot read is a refusal rather than a panic.
fn parse_images(values: Option<Vec<JsonValue>>) -> Result<Vec<ImageContent>, String> {
    values
        .unwrap_or_default()
        .into_iter()
        .map(|value| {
            serde_json::from_str::<ImageContent>(&value.to_json_text())
                .map_err(|error| format!("Invalid image: {error}"))
        })
        .collect()
}

/// A model from a command's wire object.
fn parse_model(value: &JsonValue) -> Result<Model, String> {
    serde_json::from_str::<Model>(&value.to_json_text())
        .map_err(|error| format!("Invalid model: {error}"))
}

/// The transcript store of the session, which `entries` and `tree` read.
fn store(session: &AgentSession) -> &Arc<dyn SessionStore> {
    session.store()
}

#[async_trait]
impl RpcSession for LiveSession {
    fn state(&self) -> RpcSessionState {
        RpcSessionState {
            model: self
                .session
                .model()
                .map_or(JsonValue::Null, |model| transcript::wire_json(&model)),
            thinking_level: dpi_ai::models::thinking_level_name(self.session.thinking_level())
                .to_owned(),
            is_streaming: self.session.is_streaming(),
            is_compacting: self.session.is_compacting(),
            steering_mode: queue_mode_name(self.session.steering_mode()).to_owned(),
            follow_up_mode: queue_mode_name(self.session.follow_up_mode()).to_owned(),
            session_file: self.session.session_file(),
            session_id: self.session.session_id(),
            session_name: self.session.session_name(),
            auto_compaction_enabled: self.session.auto_compaction_enabled(),
            message_count: self.session.messages().len(),
            pending_message_count: self.session.pending_message_count(),
        }
    }

    fn model_snapshot(&self) -> Vec<JsonValue> {
        self.session
            .dependencies()
            .models
            .available_models()
            .iter()
            .map(transcript::wire_json)
            .collect()
    }

    fn leaf_id(&self) -> Option<String> {
        store(&self.session).leaf_id()
    }

    fn entries(&self) -> Vec<JsonValue> {
        transcript::entries(store(&self.session).as_ref())
    }

    fn tree(&self) -> Vec<JsonValue> {
        transcript::tree(store(&self.session).as_ref())
    }

    fn registered_commands(&self) -> Vec<RpcCommandSource> {
        self.session
            .extensions()
            .commands()
            .into_iter()
            .map(|command| transcript::extension_command(&command))
            .collect()
    }

    fn prompt_templates(&self) -> Vec<RpcCommandSource> {
        self.session
            .prompt_templates()
            .iter()
            .map(transcript::template_command)
            .collect()
    }

    fn skills(&self) -> Vec<RpcCommandSource> {
        self.session
            .dependencies()
            .resources
            .skills()
            .iter()
            .map(transcript::skill_command)
            .collect()
    }

    fn messages(&self) -> Vec<JsonValue> {
        transcript::messages(&self.session.messages())
    }

    fn is_idle(&self) -> bool {
        self.session.is_idle()
    }

    async fn prompt(
        &self,
        message: &str,
        images: Option<Vec<JsonValue>>,
        streaming_behavior: Option<&str>,
        preflight: Arc<dyn for<'a> Fn(&'a str) + Send + Sync>,
    ) -> Result<(), String> {
        let images = parse_images(images)?;
        let behavior = streaming_behavior
            .map(|name| {
                parse_streaming_behavior(name)
                    .ok_or_else(|| format!("Unknown streamingBehavior: {name}"))
            })
            .transpose()?;
        // The mode's callback takes the wire spelling; the session's takes the enum. The session calls
        // it from `start_run`, before the run's first event, exactly where the original calls
        // `preflightResult`, so the answer cannot fall behind an event of the run it accepted.
        let on_disposition: Arc<dyn Fn(PromptDisposition) + Send + Sync> =
            Arc::new(move |disposition: PromptDisposition| {
                preflight(disposition_name(disposition));
            });
        self.session
            .prompt(
                message,
                PromptOptions {
                    images,
                    streaming_behavior: behavior,
                    source: Some(InputSource::Rpc),
                    preflight: Some(on_disposition),
                    ..PromptOptions::default()
                },
            )
            .await
            .map_err(|error| error.to_string())
    }

    async fn steer(&self, message: &str, images: Option<Vec<JsonValue>>) -> Result<String, String> {
        let images = parse_images(images)?;
        self.session
            .steer(message, &images, InputSource::Rpc)
            .await
            .map(|disposition| queued_disposition_name(disposition).to_owned())
            .map_err(|error| error.to_string())
    }

    async fn follow_up(
        &self,
        message: &str,
        images: Option<Vec<JsonValue>>,
    ) -> Result<String, String> {
        let images = parse_images(images)?;
        self.session
            .follow_up(message, &images, InputSource::Rpc)
            .await
            .map(|disposition| queued_disposition_name(disposition).to_owned())
            .map_err(|error| error.to_string())
    }

    async fn abort(&self) -> Result<(), String> {
        self.session.abort().await;
        Ok(())
    }

    async fn clear_queue(&self) -> JsonValue {
        let (steering, follow_up) = self.session.clear_queue();
        let mut object = JsonObject::new();
        object.insert(
            "steering",
            JsonValue::Array(steering.into_iter().map(JsonValue::String).collect()),
        );
        object.insert(
            "followUp",
            JsonValue::Array(follow_up.into_iter().map(JsonValue::String).collect()),
        );
        JsonValue::Object(object)
    }

    async fn set_model(&self, model: JsonValue) -> Result<(), String> {
        let model = parse_model(&model)?;
        self.session
            .set_model(model, ModelMutationOptions::default())
            .await
            .map_err(|error| error.to_string())
    }

    async fn cycle_model(&self) -> Result<Option<JsonValue>, String> {
        self.session
            .cycle_model(CycleDirection::Forward, ModelMutationOptions::default())
            .await
            .map(|result| result.as_ref().map(transcript::cycle_result))
            .map_err(|error| error.to_string())
    }

    async fn set_thinking_level(&self, level: &str) -> Result<(), String> {
        let level = parse_thinking_level(level)?;
        self.session
            .set_thinking_level(level, ModelMutationOptions::default());
        Ok(())
    }

    fn cycle_thinking_level(&self) -> Option<String> {
        self.session
            .cycle_thinking_level(ModelMutationOptions::default())
            .map(|level| dpi_ai::models::thinking_level_name(level).to_owned())
    }

    fn available_thinking_levels(&self) -> Vec<String> {
        self.session
            .available_thinking_levels()
            .iter()
            .map(|level| dpi_ai::models::thinking_level_name(*level).to_owned())
            .collect()
    }

    fn set_steering_mode(&self, mode: &str) {
        if let Some(mode) = parse_queue_mode(mode) {
            self.session.set_steering_mode(mode);
        }
    }

    fn set_follow_up_mode(&self, mode: &str) {
        if let Some(mode) = parse_queue_mode(mode) {
            self.session.set_follow_up_mode(mode);
        }
    }

    async fn compact(&self, custom_instructions: Option<&str>) -> Result<JsonValue, String> {
        self.session
            .compact(custom_instructions)
            .await
            .map(|result| transcript::compaction_result(&result))
            .map_err(|error| error.to_string())
    }

    fn set_auto_compaction(&self, enabled: bool) {
        self.session.set_auto_compaction_enabled(enabled);
    }

    fn set_auto_retry(&self, enabled: bool) {
        self.session.set_auto_retry_enabled(enabled);
    }

    fn abort_retry(&self) {
        self.session.abort_retry();
    }

    async fn execute_bash(
        &self,
        command: &str,
        id: Option<&str>,
        exclude_from_context: bool,
    ) -> Result<JsonValue, String> {
        bash::execute(&self.session, command, id, exclude_from_context).await
    }

    fn abort_bash(&self) {
        self.session.abort_bash();
    }

    fn session_stats(&self) -> JsonValue {
        transcript::stats(&self.session.session_stats())
    }

    async fn export_html(&self, output_path: Option<&str>) -> Result<String, String> {
        self.session
            .export_to_html(output_path, None)
            .map_err(|error| error.to_string())
    }

    fn last_assistant_text(&self) -> Option<String> {
        self.session.last_assistant_text()
    }

    fn fork_messages(&self) -> Vec<JsonValue> {
        self.session
            .user_messages_for_forking()
            .iter()
            .map(|point| {
                let mut object = JsonObject::new();
                object.insert("entryId", point.entry_id.clone());
                object.insert("text", point.text.clone());
                JsonValue::Object(object)
            })
            .collect()
    }

    fn set_session_name(&self, name: &str) {
        self.session.set_session_name(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use dpi_agent::AgentEvent;

    /// An output that keeps what was written.
    struct RecordingOutput(Mutex<Vec<String>>);

    impl ModeOutput for RecordingOutput {
        fn write(&self, text: &str) {
            self.0.lock().expect("recording lock").push(text.to_owned());
        }

        fn error(&self, _text: &str) {}
    }

    /// A mid-turn stdin EOF runs `dispose`, which aborts the turn; the abort's events must not
    /// reach the wire, because the original exits before it writes them.
    #[test]
    fn a_closed_sink_publishes_nothing() {
        let recording = Arc::new(RecordingOutput(Mutex::new(Vec::new())));
        let sink = EventSink::new(Arc::clone(&recording) as Arc<dyn ModeOutput>);
        let event = AgentSessionEvent::Agent {
            event: AgentEvent::AgentStart,
            parent_tool_call_id: None,
        };
        sink.publish(&event);
        assert_eq!(
            recording.0.lock().expect("recording lock").len(),
            1,
            "an open sink writes one line per event"
        );
        sink.close();
        sink.publish(&AgentSessionEvent::AgentSettled { aborted: true });
        assert_eq!(
            recording.0.lock().expect("recording lock").len(),
            1,
            "a closed sink writes nothing, so the aborted turn stays off the wire"
        );
    }
}
