// MCP's stdio transport over a program that something else runs, from `transports/pipe.ts`.
//
// This exists so a caller that already has a remote process - started on another machine, or by a
// supervisor this crate does not own - can speak MCP's stdio framing over it without this crate
// spawning anything. The caller supplies an `open` hook that connects the program's output to two
// handlers and returns a [`McpPipe`] for writing to it, closing its stdin, and killing it.
//
// `McpPipe::exited` is a future rather than a promise, so the transport awaits it in a task and
// turns it into a close. A failure `close()` did not cause is reported as an error first, which is
// the original's order: `emitError`, then `exit`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

use crate::error::McpError;
use crate::protocol::jsonrpc::JsonRpcMessage;
use crate::transports::lines::{JsonRpcLineReader, JsonRpcLineReaderOptions};
use crate::transports::transport::{
    ListenerGuard, McpTransport, McpTransportSendOptions, TransportCloseListener,
    TransportErrorListener, TransportEvents, TransportMessageListener,
};

const DEFAULT_CLOSE_TIMEOUT_MS: u64 = 2_000;

/// A handler for a program's output bytes.
pub type PipeHandler = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// The handlers an `open` hook connects to the program's output.
#[derive(Clone)]
pub struct McpPipeHandlers {
    on_stdout: PipeHandler,
    on_stderr: PipeHandler,
}

impl McpPipeHandlers {
    /// Feed the program's stdout bytes to the transport.
    pub fn stdout(&self, bytes: &[u8]) {
        (self.on_stdout)(bytes);
    }

    /// Feed the program's stderr bytes to the transport.
    pub fn stderr(&self, bytes: &[u8]) {
        (self.on_stderr)(bytes);
    }
}

/// A running program's stdio. `exited` must also settle after `close()`.
#[async_trait::async_trait]
pub trait McpPipe: Send + Sync {
    /// Write to the program's stdin.
    fn write(&self, data: &[u8]) -> Result<(), McpError>;

    /// Close the program's stdin, which is the first shutdown step.
    fn close_stdin(&self) -> Result<(), McpError>;

    /// Kill the program and what it started. The pipe owns cleaning up what the program started.
    fn close(&self) -> Result<(), McpError>;

    /// Settles when the program has ended, whatever the reason.
    async fn exited(&self) -> Result<(), McpError>;
}

/// Starts the program and returns a handle to its stdio.
pub type OpenHook = Arc<dyn Fn(McpPipeHandlers) -> OpenFuture + Send + Sync>;

/// The future an `open` hook returns, boxed so the transport's option stays a plain `Arc<dyn Fn>`.
pub type OpenFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Arc<dyn McpPipe>, McpError>> + Send>>;

/// How to open the program and what to do with its output.
pub struct PipeTransportOptions {
    /// Start the program; the handlers receive its output from then on.
    pub open: OpenHook,
    pub max_message_bytes: Option<usize>,
    pub max_stderr_bytes: Option<usize>,
    pub on_stderr: Option<crate::transports::lines::StderrHandler>,
    /// After closing stdin, how long the program may take to exit before `close()` kills it.
    /// Default 2000.
    pub close_timeout_ms: Option<u64>,
}

impl PipeTransportOptions {
    /// Options around one `open` hook.
    pub fn new(open: OpenHook) -> Self {
        Self {
            open,
            max_message_bytes: None,
            max_stderr_bytes: None,
            on_stderr: None,
            close_timeout_ms: None,
        }
    }
}

/// The mutable state the watcher and the transport share.
struct Shared {
    events: Arc<TransportEvents>,
    lines: Arc<Mutex<JsonRpcLineReader>>,
    closed: AtomicBool,
    ended: AtomicBool,
    exit_note: Notify,
}

impl Shared {
    /// The program ended: report an unfinished message, then close.
    fn exit(&self) {
        self.ended.store(true, Ordering::SeqCst);
        self.lines.lock().expect("lines").end();
        self.events.emit_close();
        self.exit_note.notify_waiters();
    }
}

/// A transport over a program someone else started.
pub struct PipeTransport {
    options: PipeTransportOptions,
    shared: Arc<Shared>,
    pipe: Mutex<Option<Arc<dyn McpPipe>>>,
    started: AtomicBool,
}

impl PipeTransport {
    pub fn new(options: PipeTransportOptions) -> Self {
        let events = Arc::new(TransportEvents::new());
        let message_events = Arc::clone(&events);
        let error_events = Arc::clone(&events);
        let lines = Arc::new(Mutex::new(JsonRpcLineReader::new(
            JsonRpcLineReaderOptions {
                max_message_bytes: options.max_message_bytes,
                max_stderr_bytes: options.max_stderr_bytes,
                on_stderr: options.on_stderr.clone(),
                on_message: Box::new(move |message| message_events.emit_message(&message)),
                on_error: Box::new(move |error| error_events.emit_error(&error)),
            },
        )));
        Self {
            options,
            shared: Arc::new(Shared {
                events,
                lines,
                closed: AtomicBool::new(false),
                ended: AtomicBool::new(false),
                exit_note: Notify::new(),
            }),
            pipe: Mutex::new(None),
            started: AtomicBool::new(false),
        }
    }

    /// The last `max_stderr_bytes` (default 64 KiB) of the program's stderr.
    pub fn stderr(&self) -> String {
        self.shared.lines.lock().expect("lines").stderr()
    }

    /// The listener registry, so a wrapper can re-emit through it.
    pub fn events(&self) -> &Arc<TransportEvents> {
        &self.shared.events
    }

    fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl McpTransport for PipeTransport {
    async fn start(&self) -> Result<(), McpError> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Err(McpError::transport("MCP pipe transport already started"));
        }
        if self.is_closed() {
            return Err(McpError::connection_closed());
        }
        let lines_for_stdout = Arc::clone(&self.shared.lines);
        let lines_for_stderr = Arc::clone(&self.shared.lines);
        let handlers = McpPipeHandlers {
            on_stdout: Arc::new(move |bytes: &[u8]| {
                lines_for_stdout.lock().expect("lines").read_stdout(bytes);
            }),
            on_stderr: Arc::new(move |bytes: &[u8]| {
                lines_for_stderr.lock().expect("lines").read_stderr(bytes);
            }),
        };
        let pipe = (self.options.open)(handlers).await?;
        if self.is_closed() {
            // `close()` ran while the program was starting and found nothing to shut down. Nobody
            // else awaits the exit, and a pipe may report a failure after a kill.
            let _ = pipe.close();
            return Err(McpError::connection_closed());
        }
        *self.pipe.lock().expect("pipe") = Some(Arc::clone(&pipe));

        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            match pipe.exited().await {
                Ok(()) => shared.exit(),
                Err(error) => {
                    if !shared.closed.load(Ordering::SeqCst) {
                        shared.events.emit_error(&error);
                    }
                    shared.exit();
                }
            }
        });
        Ok(())
    }

    async fn send(
        &self,
        message: JsonRpcMessage,
        _options: McpTransportSendOptions,
    ) -> Result<(), McpError> {
        if self.is_closed() || self.shared.ended.load(Ordering::SeqCst) {
            return Err(McpError::connection_closed());
        }
        let pipe = self.pipe.lock().expect("pipe").as_ref().map(Arc::clone);
        let Some(pipe) = pipe else {
            return Err(McpError::connection_closed());
        };
        let mut payload = message.to_line().into_bytes();
        payload.push(b'\n');
        pipe.write(&payload)
    }

    async fn close(&self) -> Result<(), McpError> {
        if self.shared.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let pipe = self.pipe.lock().expect("pipe").take();
        let Some(pipe) = pipe else {
            self.shared.events.emit_close();
            return Ok(());
        };
        if self.shared.ended.load(Ordering::SeqCst) {
            return Ok(());
        }
        // Shutdown per the spec: close stdin and let the program exit, then kill it.
        let _ = pipe.close_stdin();
        let timeout = Duration::from_millis(
            self.options
                .close_timeout_ms
                .unwrap_or(DEFAULT_CLOSE_TIMEOUT_MS),
        );
        if tokio::time::timeout(timeout, pipe.exited()).await.is_ok() {
            return Ok(());
        }
        let _ = pipe.close();
        let _ = pipe.exited().await;
        Ok(())
    }

    fn on_message(&self, listener: TransportMessageListener) -> ListenerGuard {
        self.shared.events.on_message(listener)
    }

    fn on_error(&self, listener: TransportErrorListener) -> ListenerGuard {
        self.shared.events.on_error(listener)
    }

    fn on_close(&self, listener: TransportCloseListener) -> ListenerGuard {
        self.shared.events.on_close(listener)
    }
}
