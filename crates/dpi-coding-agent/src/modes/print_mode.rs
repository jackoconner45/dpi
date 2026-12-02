// Print mode: send prompts once, write the answer, dispose, exit.
//
// `modes/print-mode.ts`. Two output modes share the same run: `text` writes only the last
// assistant message's text blocks and turns an error/aborted/truncated stop into exit code 1;
// `json` writes the session header first and then every session event as a JSON line.
//
// The original owns the process here (signal handlers, stdout backpressure, `process.exit`). A Rust
// library cannot, so those edges are seams: [`PrintHost`] owns the runtime and disposal, and
// [`ModeOutput`] owns the bytes. The order of the observable calls is the port: subscribe before
// binding, the header before subscribing, prompts in argument order, disposal last.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use dpi_agent::AgentMessage;
use dpi_ai_core::content::AssistantContent;
use dpi_ai_core::message::StopReason;
use dpi_ai_core::{ImageContent, JsonValue};

use crate::core::agent_session::events::AgentSessionEvent;
use crate::modes::json_event::to_json_session_event;

/// Where a mode writes its stdout and stderr. Shared as an `Arc` because an event listener writes
/// while the run is also writing.
pub trait ModeOutput: Send + Sync {
    /// Writes raw text with no newline added.
    fn write(&self, text: &str);
    /// Writes one stderr line with no newline added.
    fn error(&self, text: &str);
}

/// [`ModeOutput`] for a real process: stdout unbuffered, stderr line by line.
pub struct StdioOutput;

impl ModeOutput for StdioOutput {
    fn write(&self, text: &str) {
        let _ = crate::output_guard::write_raw_stdout(text);
    }

    fn error(&self, text: &str) {
        eprintln!("{text}");
    }
}

/// The stdout mode, which decides whether events reach the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrintMode {
    /// Only the final assistant text.
    #[default]
    Text,
    /// The session header and every event, as JSON lines.
    Json,
}

impl PrintMode {
    /// The string the original passes to `bindExtensions`.
    #[must_use]
    pub fn binding_mode(self) -> &'static str {
        match self {
            Self::Text => "print",
            Self::Json => "json",
        }
    }
}

/// `PrintModeOptions`: the prompts and the output mode.
#[derive(Debug, Default)]
pub struct PrintModeOptions {
    /// Text or JSON output.
    pub mode: PrintMode,
    /// Prompts sent after `initial_message`.
    pub messages: Vec<String>,
    /// First prompt.
    pub initial_message: Option<String>,
    /// Images attached to the first prompt.
    pub initial_images: Vec<ImageContent>,
}

/// The command-context actions print mode offers an extension, in binding order.
pub const COMMAND_CONTEXT_ACTIONS: &[&str] = &[
    "waitForIdle",
    "newSession",
    "fork",
    "navigateTree",
    "switchSession",
    "reload",
];

/// The session surface print mode drives.
#[async_trait]
pub trait PrintSession: Send + Sync {
    /// The persisted session header, when the store has one.
    fn header(&self) -> Option<JsonValue>;
    /// Subscribes to events; the listener is called with each one in emission order.
    fn subscribe(&self, listener: Arc<dyn Fn(&AgentSessionEvent) + Send + Sync>);
    /// The transcript, whose last message is the one print mode reports.
    fn messages(&self) -> Vec<AgentMessage>;
    /// `bindExtensions` with the binding mode and the action names above.
    async fn bind_extensions(&self, mode: &'static str, actions: &'static [&'static str]);
    /// Sends one prompt.
    async fn prompt(&self, text: &str, images: &[ImageContent]);
}

/// A rebind callback, which may replace the session asynchronously.
pub type RebindCallback<'a> =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> + Send + Sync + 'a>;

/// The runtime host print mode drives.
#[async_trait]
pub trait PrintHost: Send + Sync {
    /// The current session, which may change after a rebind.
    fn session(&self) -> Arc<dyn PrintSession>;
    /// Installs the callback run after a session replacement.
    fn set_rebind_session(&self, callback: Option<RebindCallback<'_>>);
    /// Disposes the runtime, once, on every exit path.
    async fn dispose(&self);
}

/// `runPrintMode`: the exit code a shell sees.
///
/// Errors from a prompt or a binding are written to stderr and become exit code 1, as the
/// original's `catch` does. Disposal always runs, including on that path.
pub async fn run_print_mode(
    host: &dyn PrintHost,
    options: PrintModeOptions,
    output: Arc<dyn ModeOutput>,
) -> u8 {
    let session = Arc::new(Mutex::new(host.session()));
    let rebind = Arc::clone(&session);
    let callback_output = Arc::clone(&output);
    host.set_rebind_session(Some(Arc::new(move || {
        let session = Arc::clone(&rebind);
        let output = Arc::clone(&callback_output);
        Box::pin(async move {
            rebind_session(host, &session, options.mode, &output).await;
        })
    })));

    let result = run(host, &options, &session, &output).await;
    host.dispose().await;
    match result {
        Ok(code) => code,
        Err(message) => {
            output.error(&message);
            1
        }
    }
}

/// The body, with the run's `try` and its `finally` split by the caller.
async fn run(
    host: &dyn PrintHost,
    options: &PrintModeOptions,
    session: &Mutex<Arc<dyn PrintSession>>,
    output: &Arc<dyn ModeOutput>,
) -> Result<u8, String> {
    if options.mode == PrintMode::Json {
        if let Some(header) = session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .header()
        {
            output.write(&format!("{}\n", header.to_json_text()));
        }
    }
    rebind_session(host, session, options.mode, output).await;

    if let Some(message) = &options.initial_message {
        current_session(session)
            .prompt(message, &options.initial_images)
            .await;
    }
    for message in &options.messages {
        current_session(session).prompt(message, &[]).await;
    }

    if options.mode == PrintMode::Text {
        return Ok(report_last_message(session, output.as_ref()));
    }
    Ok(0)
}

/// The session handle without holding the swap lock across an await.
fn current_session(session: &Mutex<Arc<dyn PrintSession>>) -> Arc<dyn PrintSession> {
    Arc::clone(&*session.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Subscribes before binding, so events emitted by `session_start` reach the wire.
async fn rebind_session(
    host: &dyn PrintHost,
    session: &Mutex<Arc<dyn PrintSession>>,
    mode: PrintMode,
    output: &Arc<dyn ModeOutput>,
) {
    let fresh = host.session();
    *session.lock().unwrap_or_else(PoisonError::into_inner) = Arc::clone(&fresh);

    if mode == PrintMode::Json {
        // The listener outlives this call, so it holds the shared writer rather than a borrow.
        let listener_output = Arc::clone(output);
        fresh.subscribe(Arc::new(move |event| match to_json_session_event(event) {
            Ok(value) => listener_output.write(&format!("{}\n", value.to_json_text())),
            Err(error) => listener_output.error(&error.to_string()),
        }));
    } else {
        fresh.subscribe(Arc::new(|_| {}));
    }
    fresh
        .bind_extensions(mode.binding_mode(), COMMAND_CONTEXT_ACTIONS)
        .await;
}

/// Writes the final assistant message and returns the corresponding exit code.
fn report_last_message(session: &Mutex<Arc<dyn PrintSession>>, output: &dyn ModeOutput) -> u8 {
    let messages = session
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .messages();
    let Some(assistant) = messages.last().and_then(AgentMessage::as_assistant) else {
        return 0;
    };
    match assistant.stop_reason {
        StopReason::Error | StopReason::Aborted => {
            let reason = match assistant.stop_reason {
                StopReason::Error => "error",
                _ => "aborted",
            };
            let message = assistant
                .error_message
                .clone()
                .unwrap_or_else(|| format!("Request {reason}"));
            output.error(&message);
            1
        }
        _ => {
            for block in &assistant.content {
                if let AssistantContent::Text(text) = block {
                    output.write(&format!("{}\n", text.text));
                }
            }
            if assistant.stop_reason == StopReason::Length {
                output.error("Response was truncated: the model reached its output token limit.");
                return 1;
            }
            0
        }
    }
}
