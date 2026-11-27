// The stdio transport: spawn a program and speak MCP over its stdin and stdout, from
// `transports/stdio.ts`.
//
// MCP's stdio rules are stricter than "pipe some JSON": the server's stdout carries nothing but
// newline-delimited JSON-RPC (a stray `console.log` breaks the connection), stderr is diagnostics,
// and shutdown is staged - close stdin, wait, `SIGTERM`, wait, `SIGKILL` - because a server that
// ignores stdin would otherwise outlive the client.
//
// ## cross-spawn
//
// The original's only npm dependency is `cross-spawn`, used for exactly one thing: on Windows, tools
// such as `npx` are `.cmd` shims, and `child_process.spawn` does not run them without a shell.
// Everywhere else `cross-spawn` is `child_process.spawn` with the arguments passed as an array - no
// shell, no quoting. This port therefore spawns `tokio::process::Command` directly: arguments are
// passed as an array, so no quoting is ever needed and no injection is possible. On Windows a `.cmd`
// shim still needs `cmd /c`, which this port does not do; that gap is documented rather than
// emulated, because emulating shim resolution means reimplementing `cmd /c`'s own quoting rules.
//
// ## Process groups
//
// On Unix the server gets its own process group and signals go to `-pid`. A server started through
// `npx` or `uvx` is a wrapper whose child is the real server; signalling only the wrapper leaves the
// server running with the pipes open.

use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::Notify;

use crate::error::McpError;
use crate::protocol::jsonrpc::JsonRpcMessage;
use crate::transports::lines::{JsonRpcLineReader, JsonRpcLineReaderOptions};
use crate::transports::transport::{
    ListenerGuard, McpTransport, McpTransportSendOptions, TransportCloseListener,
    TransportErrorListener, TransportEvents, TransportMessageListener,
};

const DEFAULT_CLOSE_TIMEOUT_MS: u64 = 2_000;
/// How long a server gets to exit on its own after stdin closes, before it is sent SIGTERM.
const STDIN_CLOSE_GRACE_MS: u64 = 500;
/// Read buffer per stdout chunk, larger than a pipe's capacity so a message usually arrives in one
/// read.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// How to start the server and what to do with its output.
pub struct StdioTransportOptions {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<std::path::PathBuf>,
    /// Added to the environment, on top of the inherited one unless `inherit_env` is false.
    pub env: Vec<(String, String)>,
    pub inherit_env: bool,
    /// Whether stderr is piped to the transport and its `on_stderr` (the default) or left to the
    /// host, which is what `stderr?: "inherit"` selects in the original.
    pub stderr_piped: bool,
    pub on_stderr: Option<crate::transports::lines::StderrHandler>,
    pub max_message_bytes: Option<usize>,
    pub max_stderr_bytes: Option<usize>,
    /// How long the server may take to exit after SIGTERM before SIGKILL. Default 2000.
    pub close_timeout_ms: Option<u64>,
}

impl StdioTransportOptions {
    /// Options for `command` with no arguments, inheriting the environment and piping stderr.
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            inherit_env: true,
            stderr_piped: true,
            on_stderr: None,
            max_message_bytes: None,
            max_stderr_bytes: None,
            close_timeout_ms: None,
        }
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }
}

/// A server started as a child process.
pub struct StdioTransport {
    options: StdioTransportOptions,
    events: Arc<TransportEvents>,
    lines: Arc<Mutex<JsonRpcLineReader>>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    pid: AtomicU32,
    exited: Arc<Notify>,
    exited_flag: Arc<AtomicBool>,
    started: AtomicBool,
    closed: AtomicBool,
}

impl StdioTransport {
    pub fn new(options: StdioTransportOptions) -> Self {
        let events = Arc::new(TransportEvents::new());
        // The reader's callbacks go through the shared registry, so listeners added after `start`
        // still hear from a server that answered before they subscribed.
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
            events,
            lines,
            stdin: tokio::sync::Mutex::new(None),
            pid: AtomicU32::new(0),
            exited: Arc::new(Notify::new()),
            exited_flag: Arc::new(AtomicBool::new(false)),
            started: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }
    }

    /// The child's process id, once started.
    pub fn pid(&self) -> Option<u32> {
        match self.pid.load(Ordering::SeqCst) {
            0 => None,
            pid => Some(pid),
        }
    }

    /// The last `max_stderr_bytes` (default 64 KiB) of the server's stderr.
    pub fn stderr(&self) -> String {
        self.lines.lock().expect("lines").stderr()
    }

    /// The listener registry, so a wrapper can re-emit through it.
    pub fn events(&self) -> &Arc<TransportEvents> {
        &self.events
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn build_command(&self) -> Command {
        let mut command = Command::new(&self.options.command);
        command.args(&self.options.args);
        if let Some(cwd) = &self.options.cwd {
            command.current_dir(cwd);
        }
        if !self.options.inherit_env {
            command.env_clear();
        }
        for (name, value) in &self.options.env {
            command.env(name, value);
        }
        command.stdin(Stdio::piped());
        command.stdout(Stdio::piped());
        if self.options.stderr_piped {
            command.stderr(Stdio::piped());
        } else {
            command.stderr(Stdio::inherit());
        }
        // The transport, not tokio, decides how a running child is stopped: `close` stages the
        // signals, and dropping the transport without closing it should leave the server running.
        command.kill_on_drop(false);
        #[cfg(unix)]
        {
            // Own process group, so closing the transport can terminate the server's children too.
            command.process_group(0);
        }
        command
    }

    /// Wait for the child to exit, up to `timeout`. Returns whether it exited.
    async fn wait_exit(&self, timeout: Duration) -> bool {
        if self.exited_flag.load(Ordering::SeqCst) {
            return true;
        }
        let notified = self.exited.notified();
        tokio::pin!(notified);
        // Register before the second check, so an exit between the two cannot be missed.
        notified.as_mut().enable();
        if self.exited_flag.load(Ordering::SeqCst) {
            return true;
        }
        tokio::time::timeout(timeout, notified).await.is_ok()
    }
}

#[async_trait::async_trait]
impl McpTransport for StdioTransport {
    async fn start(&self) -> Result<(), McpError> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Err(McpError::transport("MCP stdio transport already started"));
        }
        if self.is_closed() {
            return Err(McpError::connection_closed());
        }
        let mut command = self.build_command();
        let mut child = command.spawn().map_err(|error| {
            McpError::Io(format!("failed to start {}: {error}", self.options.command))
        })?;
        self.pid.store(child.id().unwrap_or(0), Ordering::SeqCst);
        *self.stdin.lock().await = child.stdin.take();

        if let Some(mut stdout) = child.stdout.take() {
            let lines = Arc::clone(&self.lines);
            tokio::spawn(async move {
                let mut buffer = vec![0u8; READ_CHUNK_BYTES];
                loop {
                    match stdout.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => lines.lock().expect("lines").read_stdout(&buffer[..read]),
                    }
                }
            });
        }
        if let Some(mut stderr) = child.stderr.take() {
            let lines = Arc::clone(&self.lines);
            tokio::spawn(async move {
                let mut buffer = vec![0u8; READ_CHUNK_BYTES];
                loop {
                    match stderr.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => lines.lock().expect("lines").read_stderr(&buffer[..read]),
                    }
                }
            });
        }

        let lines = Arc::clone(&self.lines);
        let events = Arc::clone(&self.events);
        let exited = Arc::clone(&self.exited);
        let exited_flag = Arc::clone(&self.exited_flag);
        tokio::spawn(async move {
            let _ = child.wait().await;
            lines.lock().expect("lines").end();
            exited_flag.store(true, Ordering::SeqCst);
            events.emit_close();
            exited.notify_waiters();
        });
        Ok(())
    }

    async fn send(
        &self,
        message: JsonRpcMessage,
        _options: McpTransportSendOptions,
    ) -> Result<(), McpError> {
        if !self.started.load(Ordering::SeqCst) || self.is_closed() {
            return Err(McpError::connection_closed());
        }
        let mut payload = message.to_line().into_bytes();
        payload.push(b'\n');
        let mut stdin = self.stdin.lock().await;
        let Some(stdin) = stdin.as_mut() else {
            return Err(McpError::connection_closed());
        };
        stdin.write_all(&payload).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn close(&self) -> Result<(), McpError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let pid = self.pid();
        // Closing stdin is the spec's first shutdown step: a well-behaved server exits on EOF.
        drop(self.stdin.lock().await.take());
        let Some(pid) = pid else {
            self.events.emit_close();
            return Ok(());
        };
        let close_timeout = Duration::from_millis(
            self.options
                .close_timeout_ms
                .unwrap_or(DEFAULT_CLOSE_TIMEOUT_MS),
        );
        let grace = close_timeout.min(Duration::from_millis(STDIN_CLOSE_GRACE_MS));
        if self.wait_exit(grace).await {
            // The server exited on its own; children it left behind still hold the pipes, so the
            // group is signalled anyway, as the original does from its `close` handler.
            signal_tree(pid, SIGTERM);
            return Ok(());
        }
        signal_tree(pid, SIGTERM);
        if self.wait_exit(close_timeout).await {
            return Ok(());
        }
        signal_tree(pid, SIGKILL);
        self.wait_exit(close_timeout).await;
        Ok(())
    }

    fn on_message(&self, listener: TransportMessageListener) -> ListenerGuard {
        self.events.on_message(listener)
    }

    fn on_error(&self, listener: TransportErrorListener) -> ListenerGuard {
        self.events.on_error(listener)
    }

    fn on_close(&self, listener: TransportCloseListener) -> ListenerGuard {
        self.events.on_close(listener)
    }
}

const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;

/// Signal every process in `pid`'s group, falling back to the process itself.
///
/// Negative pid is the whole group: wrappers like `npx` or `uvx` must not leave the server behind.
/// This is the port's only `unsafe`, and it is one call: `kill(2)` takes no pointer and is
/// thread-safe.
#[cfg(unix)]
#[allow(unsafe_code)]
fn signal_tree(pid: u32, signal: i32) {
    // SAFETY: `kill` is thread-safe and takes integers only; a failure means the group is gone.
    let sent = unsafe { libc::kill(-(pid as i32), signal) };
    if sent != 0 {
        // The group is gone or was never created; fall back to the direct child.
        unsafe {
            libc::kill(pid as i32, signal);
        }
    }
}

#[cfg(not(unix))]
fn signal_tree(pid: u32, _signal: i32) {
    // Windows has no signals. A server started as a `.cmd` shim is left to exit when the client
    // process ends, which is the case that matters for a dropped connection; see the module
    // comment for what this port does not emulate.
    let _ = pid;
}
