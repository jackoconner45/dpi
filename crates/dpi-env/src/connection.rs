// `Connection`, mirroring `packages/env/src/connection.ts`.
//
// One connection to a dpi-env daemon: started lazily on the first request and started again after it is lost. The
// daemon is a child process speaking the wire protocol in `packages/env/docs/protocol.md`; requests in flight when it
// is lost fail with `RemoteError { code: "unknown", lost: true }`.
//
// Wire framing (protocol version 1): `u32 length` (bytes after this field) `u8 type` `u32 id` `u32 jsonLength`
// `json` `payload`, big-endian; frames at most 16 MiB. After startup noise, the daemon's first output is the sync
// line `PI-ENV <token>\n`. Requests are `{...json, op}`; results/errors/events are correlated by id.
//
// Async + `Arc`: replies arrive on a background reader task while a caller awaits a different request, so `Connection`
// is `Send + Sync` and holds `std::sync::Mutex` for shared state (no `chord` `Context` is stored).

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, oneshot};

use crate::cancellation::Cancellation;

// Frame types (docs/protocol.md).
const REQUEST: u8 = 1;
const RESULT: u8 = 2;
const ERROR: u8 = 3;
const EVENT: u8 = 4;
const CANCEL: u8 = 5;
const PING: u8 = 6;

const MAX_FRAME: usize = 16 * 1024 * 1024;
const PING_INTERVAL: Duration = Duration::from_millis(5000);
/// The daemon pings every five seconds; this much silence means the connection is gone.
const SILENCE_LIMIT: Duration = Duration::from_millis(30_000);
/// How long starting the daemon and its `hello` may take.
const START_TIMEOUT: Duration = Duration::from_millis(60_000);
/// How long an aborted request waits for the daemon's answer to its cancel before settling as aborted on its own.
const ABORT_GRACE: Duration = Duration::from_millis(1000);
/// How much stderr a startup error shows.
const STDERR_TAIL_CHARS: usize = 2000;
const STDERR_TAIL_LINES: usize = 20;
const PROTOCOL: u64 = 1;

/// JSON object, as in the original `Json = Record<string, unknown>`.
pub type Json = Map<String, Value>;

/// A failure reported by the daemon, with its Node-style code.
#[derive(Clone, Debug)]
pub struct RemoteError {
    /// The message.
    pub message: String,
    /// Node-style code, or `unknown`.
    pub code: String,
    /// The path involved, when the daemon reports one.
    pub path: Option<String>,
    /// All fields of the error frame.
    pub fields: Value,
}

impl RemoteError {
    /// A `RemoteError` from a JSON error object.
    pub fn from_fields(fields: Value) -> RemoteError {
        let message = fields
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Remote operation failed")
            .to_string();
        let code = fields
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let path = fields
            .get("path")
            .and_then(Value::as_str)
            .map(|p| p.to_string());
        RemoteError {
            message,
            code,
            path,
            fields,
        }
    }

    /// `lost` connection error.
    pub fn lost(message: impl Into<String>) -> RemoteError {
        let message = message.into();
        RemoteError {
            message: message.clone(),
            code: "unknown".to_string(),
            path: None,
            fields: serde_json::json!({ "code": "unknown", "message": message, "lost": true }),
        }
    }

    /// `Connection closed`.
    pub fn closed() -> RemoteError {
        RemoteError::from_fields(
            serde_json::json!({ "code": "unknown", "message": "Connection closed" }),
        )
    }

    /// `aborted`.
    pub fn aborted() -> RemoteError {
        RemoteError::from_fields(serde_json::json!({ "code": "aborted", "message": "aborted" }))
    }

    /// `spawn_error`.
    pub fn spawn_error(message: impl Into<String>) -> RemoteError {
        let message = message.into();
        RemoteError::from_fields(serde_json::json!({ "code": "spawn_error", "message": message }))
    }

    /// Whether `lost` is set (connection lost, not a refused request).
    pub fn is_connection_lost(&self) -> bool {
        self.fields.get("lost") == Some(&Value::Bool(true))
    }

    /// Rebuild with a different message (keeping other fields), as `Connection` does for startup stderr.
    pub fn with_message(&self, message: String) -> RemoteError {
        let mut fields = self.fields.clone();
        if let Value::Object(map) = &mut fields {
            map.insert("message".to_string(), Value::String(message.clone()));
        }
        RemoteError {
            message,
            code: self.code.clone(),
            path: self.path.clone(),
            fields,
        }
    }
}

impl fmt::Display for RemoteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RemoteError {}

/// Whether an error means the connection was lost, not that the daemon refused the request.
pub fn is_connection_lost(error: &RemoteError) -> bool {
    error.is_connection_lost()
}

/// What `hello` reports about the remote machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteInfo {
    /// Protocol version.
    pub protocol: u64,
    /// Daemon version.
    pub version: String,
    /// `linux`/`windows`/`macos`/`android` (Rust spelling; `node_platform` maps to Node's).
    pub os: String,
    /// `x86_64`/`aarch64` (Rust spelling; `node_platform` maps to Node's).
    pub arch: String,
    /// Remote home directory.
    pub home: String,
    /// Remote temp directory.
    pub tmpdir: String,
    /// Path separator: `/`, or `\` on Windows.
    pub separator: String,
    /// The daemon's working directory.
    pub cwd: String,
    /// Windows per-drive working directories (`=C:` variables).
    pub drive_cwds: HashMap<String, String>,
    /// Process id.
    pub pid: u64,
    /// Operations added to protocol 1 that this daemon supports; absent from older daemons.
    pub features: Option<Vec<String>>,
}

impl RemoteInfo {
    fn from_json(json: &Value) -> RemoteInfo {
        let get = |key: &str| json.get(key).and_then(Value::as_str).map(|s| s.to_string());
        let drive_cwds = json
            .get("driveCwds")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect::<HashMap<_, _>>()
            })
            .unwrap_or_default();
        RemoteInfo {
            protocol: json.get("protocol").and_then(Value::as_u64).unwrap_or(0),
            version: get("version").unwrap_or_default(),
            os: get("os").unwrap_or_default(),
            arch: get("arch").unwrap_or_default(),
            home: get("home").unwrap_or_default(),
            tmpdir: get("tmpdir").unwrap_or_default(),
            separator: get("separator").unwrap_or_else(|| "/".to_string()),
            cwd: get("cwd").unwrap_or_default(),
            drive_cwds,
            pid: json.get("pid").and_then(Value::as_u64).unwrap_or(0),
            features: json.get("features").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            }),
        }
    }
}

/// Node's names for the daemon's system and architecture (`windows`→`win32`, `macos`→`darwin`, `x86_64`→`x64`, ...).
pub fn node_platform(info: &RemoteInfo) -> NodePlatform {
    let platform = match info.os.as_str() {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
    .to_string();
    let arch = match info.arch.as_str() {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
    .to_string();
    NodePlatform { platform, arch }
}

/// `{ platform, arch }` in Node's spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodePlatform {
    /// Node `process.platform` name.
    pub platform: String,
    /// Node `process.arch` name.
    pub arch: String,
}

/// A command that starts the daemon, before its `serve --token <hex>` arguments.
pub type CommandFuture = Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send>>;

/// `ConnectionOptions.command`: a fixed command, or a function computing it at each start.
#[derive(Clone)]
pub enum CommandSource {
    /// Fixed command vector.
    Command(Vec<String>),
    /// Computes the command at each start; failure fails that start, next request retries.
    Async(Arc<dyn Fn() -> CommandFuture + Send + Sync>),
    /// Test-only seam, not in the original: an **in-process** daemon instead of a spawned child, so a test can drive
    /// the wire protocol (framing, ids, keepalive, teardown) without a daemon binary. The production paths above are
    /// untouched by it.
    Duplex(DuplexLaunch),
}

/// The client's ends of an in-process daemon's pipes, returned by [`DuplexLaunch::launch`].
///
/// The test-only counterpart of `child.stdin`/`child.stdout`/`child.stderr`: whatever a spawned daemon would read
/// from its stdin arrives on `stdin`'s other end, and whatever the test writes to `stdout`/`stderr` arrives at the
/// `Connection` as its daemon's output.
pub struct DuplexDaemon {
    /// The client's end of the daemon's stdin pipe.
    pub stdin: tokio::io::DuplexStream,
    /// The client's end of the daemon's stdout pipe.
    pub stdout: tokio::io::DuplexStream,
    /// The client's end of the daemon's stderr pipe.
    pub stderr: tokio::io::DuplexStream,
    /// The test-only counterpart of the spawned child's exit status: the code the daemon exits with. `None` never
    /// reports one, so the connection only learns about the end from its pipes.
    pub exit: Option<tokio::sync::oneshot::Receiver<i32>>,
}

/// Test-only: the in-process daemon factory and the timing overrides a test needs to reach the keepalive and
/// silence decisions without waiting the production durations.
#[derive(Clone)]
pub struct DuplexLaunch {
    /// Called with the argument vector a spawned daemon would have received (`serve --token <hex>`).
    pub launch: Arc<dyn Fn(Vec<String>) -> DuplexDaemon + Send + Sync>,
    /// Overrides `PING_INTERVAL_MS`; `None` keeps it.
    pub ping_interval: Option<Duration>,
    /// Overrides `SILENCE_LIMIT_MS`; `None` keeps it.
    pub silence_limit: Option<Duration>,
    /// Overrides `START_TIMEOUT_MS`; `None` keeps it.
    pub start_timeout: Option<Duration>,
}

/// `ConnectionOptions`.
#[derive(Clone)]
pub struct ConnectionOptions {
    /// Command that starts the daemon before `serve --token <hex>`.
    pub command: CommandSource,
    /// Receives the daemon's and transport's diagnostic output.
    pub on_log: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

/// A reply to a request.
#[derive(Clone, Debug)]
pub struct Reply {
    /// The result JSON object.
    pub json: Value,
    /// Raw payload bytes.
    pub payload: Vec<u8>,
    /// The daemon session that answered; handles are valid only while it lives.
    pub session: u64,
}

/// `RequestOptions`.
#[derive(Default)]
pub struct RequestOptions {
    /// Raw payload appended to the frame.
    pub payload: Option<Vec<u8>>,
    /// Aborting while connecting rejects at once with `aborted`; after the request was sent, sends `cancel`.
    pub cancellation: Option<Cancellation>,
    /// Progress events of the request.
    pub on_event: Option<OnEvent>,
    /// The request's id and session, for `kill`. Called before the request is written.
    pub on_start: Option<Box<dyn FnMut(u64, u64) + Send>>,
    /// Only run in this daemon session; fails instead of reaching a daemon that never opened the handle.
    pub session: Option<u64>,
}

/// `RequestOptions.onEvent`.
pub type OnEvent = Box<dyn FnMut(Value, Vec<u8>) + Send>;

struct Pending {
    result_tx: oneshot::Sender<Result<Reply, RemoteError>>,
    on_event: Option<OnEvent>,
}

struct Session {
    id: u64,
    token: String,
    info: StdMutex<RemoteInfo>,
    /// The daemon's stdin: a spawned child's pipe, or the test seam's duplex half.
    stdin: Mutex<Box<dyn AsyncWrite + Send + Unpin>>,
    pending: StdMutex<HashMap<u64, Pending>>,
    live: AtomicBool,
    ready: AtomicBool,
    last_seen: StdMutex<Instant>,
    /// The task waiting for the daemon to exit; aborting it drops the child, which `kill_on_drop` kills.
    child_waiter: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    stderr_tail: StdMutex<String>,
    synced: AtomicBool,
    buffered: StdMutex<Vec<u8>>,
}

/// `promise`, or `aborted` as soon as `cancellation` aborts; the inner future itself goes on.
pub async fn until_aborted<T, F: Future<Output = T>>(
    future: F,
    cancellation: Option<&Cancellation>,
) -> Result<T, RemoteError> {
    match cancellation {
        None => Ok(future.await),
        Some(c) => {
            if c.aborted() {
                return Err(RemoteError::aborted());
            }
            tokio::select! {
                value = future => Ok(value),
                _ = c.cancelled() => Err(RemoteError::aborted()),
            }
        }
    }
}

/// One connection to a dpi-env daemon.
pub struct Connection {
    inner: Arc<ConnectionInner>,
}

struct ConnectionInner {
    options: ConnectionOptions,
    session: Mutex<Option<Arc<Session>>>,
    start_lock: Mutex<()>,
    sessions: AtomicU64,
    next_id: AtomicU64,
    closed: AtomicBool,
    /// `PING_INTERVAL_MS`, unless the test seam overrides it.
    ping_interval: Duration,
    /// `SILENCE_LIMIT_MS`.
    silence_limit: Duration,
    /// `START_TIMEOUT_MS`.
    start_timeout: Duration,
}

impl Connection {
    /// A connection that starts the daemon lazily on the first request.
    pub fn new(options: ConnectionOptions) -> Connection {
        let (ping_interval, silence_limit, start_timeout) = match &options.command {
            CommandSource::Duplex(launch) => (
                launch.ping_interval.unwrap_or(PING_INTERVAL),
                launch.silence_limit.unwrap_or(SILENCE_LIMIT),
                launch.start_timeout.unwrap_or(START_TIMEOUT),
            ),
            CommandSource::Command(_) | CommandSource::Async(_) => {
                (PING_INTERVAL, SILENCE_LIMIT, START_TIMEOUT)
            }
        };
        Connection {
            inner: Arc::new(ConnectionInner {
                options,
                session: Mutex::new(None),
                start_lock: Mutex::new(()),
                sessions: AtomicU64::new(0),
                next_id: AtomicU64::new(1),
                closed: AtomicBool::new(false),
                ping_interval,
                silence_limit,
                start_timeout,
            }),
        }
    }

    /// Connect if needed and return what the daemon reported about its machine.
    pub async fn info(
        &self,
        cancellation: Option<&Cancellation>,
    ) -> Result<RemoteInfo, RemoteError> {
        let (info, _) = until_aborted(self.connect(), cancellation).await??;
        Ok(info)
    }

    /// Connect if needed and return the live session's id.
    pub async fn session(&self) -> Result<u64, RemoteError> {
        Ok(self.connect().await?.1.id)
    }

    /// Send a request. `cancellation` after send sends `cancel`; settles with the daemon's answer or `aborted`.
    pub async fn request(
        &self,
        op: &str,
        json: Json,
        options: RequestOptions,
    ) -> Result<Reply, RemoteError> {
        let cancellation = options.cancellation.clone();
        if let Some(session_id) = options.session {
            let current = self.inner.session.lock().await.clone();
            match current {
                Some(s) if s.id == session_id && s.live.load(Ordering::SeqCst) => {
                    return self.send(s, op, json, options).await;
                }
                _ => return Err(RemoteError::lost("dpi-env connection lost")),
            }
        }
        let (_, session) = until_aborted(self.connect(), cancellation.as_ref()).await??;
        self.send(session, op, json, options).await
    }

    /// Stop the daemon; it kills everything it started.
    pub fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let session = inner.session.lock().await.take();
            if let Some(session) = session {
                teardown(&inner, &session, RemoteError::closed()).await;
            }
        });
    }

    /// Kill one `exec` without aborting it.
    pub async fn kill(&self, id: u64, session: u64) {
        let current = self.inner.session.lock().await.clone();
        if let Some(current) = current {
            if current.id == session && current.live.load(Ordering::SeqCst) {
                let _ = write_frame(
                    &current,
                    CANCEL,
                    id,
                    &serde_json::json!({ "mode": "kill" }),
                    &[],
                )
                .await;
            }
        }
    }

    async fn connect(&self) -> Result<(RemoteInfo, Arc<Session>), RemoteError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(RemoteError::closed());
        }
        if let Some(session) = self.inner.session.lock().await.clone() {
            if session.live.load(Ordering::SeqCst) {
                let info = session.info.lock().unwrap().clone();
                return Ok((info, session));
            }
        }
        let _guard = self.inner.start_lock.lock().await;
        if let Some(session) = self.inner.session.lock().await.clone() {
            if session.live.load(Ordering::SeqCst) {
                let info = session.info.lock().unwrap().clone();
                return Ok((info, session));
            }
        }
        self.start().await
    }

    async fn start(&self) -> Result<(RemoteInfo, Arc<Session>), RemoteError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(RemoteError::closed());
        }
        let token = random_hex(16);
        // The daemon is either spawned as a child process (the original's only path) or, through the test seam,
        // attached in-process; both yield its three pipes and, where the platform reports it, its exit status.
        let (stdin, stdout, stderr, exit): DaemonPipes = match &self.inner.options.command {
            CommandSource::Duplex(launch) => {
                let daemon = (launch.launch)(vec![
                    "serve".to_string(),
                    "--token".to_string(),
                    token.clone(),
                ]);
                (
                    Box::new(daemon.stdin),
                    Box::new(daemon.stdout),
                    Box::new(daemon.stderr),
                    match daemon.exit {
                        Some(exit) => DaemonExit::Reported(exit),
                        None => DaemonExit::Unreported,
                    },
                )
            }
            CommandSource::Command(cmd) => spawn_daemon(cmd.clone(), &token)?,
            CommandSource::Async(f) => {
                let command = match f().await {
                    Ok(c) => c,
                    Err(message) => {
                        return Err(RemoteError::from_fields(serde_json::json!({
                            "code": "spawn_error", "message": message, "lost": true
                        })));
                    }
                };
                if self.inner.closed.load(Ordering::SeqCst) {
                    return Err(RemoteError::closed());
                }
                spawn_daemon(command, &token)?
            }
        };
        let session_id = self.inner.sessions.fetch_add(1, Ordering::SeqCst) + 1;
        let session = Arc::new(Session {
            id: session_id,
            token: token.clone(),
            info: StdMutex::new(RemoteInfo::from_json(&Value::Null)),
            stdin: Mutex::new(stdin),
            pending: StdMutex::new(HashMap::new()),
            live: AtomicBool::new(true),
            ready: AtomicBool::new(false),
            last_seen: StdMutex::new(Instant::now()),
            child_waiter: StdMutex::new(None),
            stderr_tail: StdMutex::new(String::new()),
            synced: AtomicBool::new(false),
            buffered: StdMutex::new(Vec::new()),
        });
        *self.inner.session.lock().await = Some(Arc::clone(&session));

        // A daemon that exits fails the session at once - a process it started may keep a pipe open - and before
        // `hello` it fails the start with the exit code the original reports.
        {
            let waiter_session = Arc::clone(&session);
            let inner = Arc::clone(&self.inner);
            let handle = tokio::spawn(async move {
                let code = match exit {
                    DaemonExit::Child(mut child) => {
                        child.wait().await.ok().and_then(|status| status.code())
                    }
                    DaemonExit::Reported(exit) => exit.await.ok(),
                    DaemonExit::Unreported => return,
                };
                // This task reported the exit; a teardown elsewhere aborts it instead of finding it here.
                waiter_session.child_waiter.lock().unwrap().take();
                let error = match (waiter_session.ready.load(Ordering::SeqCst), code) {
                    (false, Some(code)) => RemoteError::lost(format!(
                        "dpi-env exited with code {code} before it was ready"
                    )),
                    _ => RemoteError::lost("dpi-env connection lost"),
                };
                teardown(&inner, &waiter_session, error).await;
            });
            *session.child_waiter.lock().unwrap() = Some(handle);
        }

        // stderr diagnostics
        {
            let session = Arc::clone(&session);
            let on_log = self.inner.options.on_log.clone();
            tokio::spawn(async move {
                let mut stderr = stderr;
                let mut buf = [0u8; 8192];
                loop {
                    match stderr.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                            if !session.ready.load(Ordering::SeqCst) {
                                let mut tail = session.stderr_tail.lock().unwrap();
                                tail.push_str(&text);
                                let keep = tail.chars().count().saturating_sub(STDERR_TAIL_CHARS);
                                if keep > 0 {
                                    *tail = tail.chars().skip(keep).collect();
                                }
                            }
                            if let Some(on_log) = &on_log {
                                on_log(text);
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }

        // stdout reader + framing
        {
            let session = Arc::clone(&session);
            let inner = Arc::clone(&self.inner);
            tokio::spawn(async move {
                let mut stdout = stdout;
                let mut buf = [0u8; 8192];
                loop {
                    if !session.live.load(Ordering::SeqCst) {
                        break;
                    }
                    match stdout.read(&mut buf).await {
                        Ok(0) => {
                            teardown(
                                &inner,
                                &session,
                                RemoteError::lost("dpi-env connection lost"),
                            )
                            .await;
                            break;
                        }
                        Ok(n) => on_data(&inner, &session, &buf[..n]).await,
                        Err(_) => {
                            teardown(
                                &inner,
                                &session,
                                RemoteError::lost("dpi-env connection lost"),
                            )
                            .await;
                            break;
                        }
                    }
                }
            });
        }

        // keepalive ping + silence check
        {
            let session = Arc::clone(&session);
            let inner = Arc::clone(&self.inner);
            let ping_interval = self.inner.ping_interval;
            let silence_limit = self.inner.silence_limit;
            tokio::spawn(async move {
                let mut interval = tokio::time::interval_at(
                    tokio::time::Instant::now() + ping_interval,
                    ping_interval,
                );
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    if !session.live.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = write_frame(&session, PING, 0, &serde_json::json!({}), &[]).await;
                    if session.last_seen.lock().unwrap().elapsed() > silence_limit {
                        teardown(
                            &inner,
                            &session,
                            RemoteError::lost("dpi-env connection timed out"),
                        )
                        .await;
                        break;
                    }
                }
            });
        }

        // hello with start timeout
        let mut hello_json = Json::new();
        hello_json.insert("protocol".to_string(), Value::from(PROTOCOL));
        let hello = self.send(
            Arc::clone(&session),
            "hello",
            hello_json,
            RequestOptions::default(),
        );
        match tokio::time::timeout(self.inner.start_timeout, hello).await {
            Ok(Ok(reply)) => {
                let protocol = reply
                    .json
                    .get("protocol")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if protocol != PROTOCOL {
                    let err = RemoteError::lost(format!("Unsupported protocol {protocol}"));
                    teardown(&self.inner, &session, err.clone()).await;
                    return Err(err);
                }
                let info = RemoteInfo::from_json(&reply.json);
                *session.info.lock().unwrap() = info.clone();
                session.ready.store(true, Ordering::SeqCst);
                *session.stderr_tail.lock().unwrap() = String::new();
                Ok((info, session))
            }
            Ok(Err(err)) => {
                let message = with_stderr(&err.message, &session.stderr_tail.lock().unwrap());
                let failure = err.with_message(message);
                teardown(&self.inner, &session, failure.clone()).await;
                Err(failure)
            }
            Err(_) => {
                let err = RemoteError::lost(format!(
                    "dpi-env did not answer within {} s",
                    self.inner.start_timeout.as_secs()
                ));
                let failure = err.with_message(with_stderr(
                    &err.message,
                    &session.stderr_tail.lock().unwrap(),
                ));
                teardown(&self.inner, &session, failure.clone()).await;
                Err(failure)
            }
        }
    }

    async fn send(
        &self,
        session: Arc<Session>,
        op: &str,
        json: Json,
        mut options: RequestOptions,
    ) -> Result<Reply, RemoteError> {
        if !session.live.load(Ordering::SeqCst) {
            return Err(RemoteError::lost("dpi-env connection lost"));
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (result_tx, result_rx) = oneshot::channel();
        let mut json = json;
        json.insert("op".to_string(), Value::String(op.to_string()));
        {
            let mut pending = session.pending.lock().unwrap();
            pending.insert(
                id,
                Pending {
                    result_tx,
                    on_event: options.on_event.take(),
                },
            );
        }
        if let Some(mut on_start) = options.on_start.take() {
            on_start(id, session.id);
        }
        let payload = options.payload.clone().unwrap_or_default();
        let _ = write_frame(&session, REQUEST, id, &Value::Object(json), &payload).await;

        let mut result_rx = Box::pin(result_rx);
        match options.cancellation.clone() {
            None => match result_rx.await {
                Ok(res) => res,
                Err(_) => Err(RemoteError::closed()),
            },
            Some(c) => {
                if c.aborted() {
                    let _ = write_frame(&session, CANCEL, id, &serde_json::json!({}), &[]).await;
                    return match tokio::time::timeout(ABORT_GRACE, &mut result_rx).await {
                        Ok(Ok(res)) => res,
                        Ok(Err(_)) => Err(RemoteError::closed()),
                        Err(_) => {
                            session.pending.lock().unwrap().remove(&id);
                            Err(RemoteError::aborted())
                        }
                    };
                }
                tokio::select! {
                    res = &mut result_rx => match res { Ok(r) => r, Err(_) => Err(RemoteError::closed()) },
                    _ = c.cancelled() => {
                        let _ = write_frame(&session, CANCEL, id, &serde_json::json!({}), &[]).await;
                        match tokio::time::timeout(ABORT_GRACE, &mut result_rx).await {
                            Ok(Ok(res)) => res,
                            Ok(Err(_)) => Err(RemoteError::closed()),
                            Err(_) => {
                                session.pending.lock().unwrap().remove(&id);
                                Err(RemoteError::aborted())
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A daemon's three pipes and where its exit status comes from, as `start` takes them.
type DaemonPipes = (
    Box<dyn AsyncWrite + Send + Unpin>,
    Box<dyn AsyncRead + Send + Unpin>,
    Box<dyn AsyncRead + Send + Unpin>,
    DaemonExit,
);

/// Where a session's daemon exit status comes from.
#[allow(clippy::large_enum_variant)]
enum DaemonExit {
    /// A spawned daemon process.
    Child(Child),
    /// The test seam's reported exit code.
    Reported(tokio::sync::oneshot::Receiver<i32>),
    /// Nothing reports an exit: the end is only visible as the pipes closing.
    Unreported,
}

/// Start the daemon process and take its three pipes, appending the `serve --token <hex>` arguments.
fn spawn_daemon(command: Vec<String>, token: &str) -> Result<DaemonPipes, RemoteError> {
    let Some((program, args)) = command.split_first() else {
        return Err(RemoteError::spawn_error("No daemon command"));
    };
    let mut full_args: Vec<String> = args.to_vec();
    full_args.push("serve".to_string());
    full_args.push("--token".to_string());
    full_args.push(token.to_string());
    let mut child = Command::new(program)
        .args(&full_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Teardown aborts the waiter, which drops the child; this is what kills a daemon that has not exited.
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            RemoteError::from_fields(
                serde_json::json!({ "code": "spawn_error", "message": e.to_string(), "lost": true }),
            )
        })?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let stdin = child.stdin.take().expect("piped stdin");
    Ok((
        Box::new(stdin),
        Box::new(stdout),
        Box::new(stderr),
        DaemonExit::Child(child),
    ))
}

async fn on_data(inner: &Arc<ConnectionInner>, session: &Arc<Session>, chunk: &[u8]) {
    *session.last_seen.lock().unwrap() = Instant::now();
    session.buffered.lock().unwrap().extend_from_slice(chunk);
    if !session.synced.load(Ordering::SeqCst) {
        let marker = format!("PI-ENV {}\n", session.token).into_bytes();
        let all = session.buffered.lock().unwrap().clone();
        match find_subslice(&all, &marker) {
            None => {
                if all.len() > 1024 * 1024 {
                    let mut buffered = session.buffered.lock().unwrap();
                    let drop = buffered.len() - marker.len();
                    buffered.drain(..drop);
                }
                return;
            }
            Some(index) => {
                let noise = String::from_utf8_lossy(&all[..index]).trim().to_string();
                if !noise.is_empty() {
                    if let Some(on_log) = &inner.options.on_log {
                        on_log(noise);
                    }
                }
                session
                    .buffered
                    .lock()
                    .unwrap()
                    .drain(..index + marker.len());
                session.synced.store(true, Ordering::SeqCst);
            }
        }
    }
    loop {
        if !session.live.load(Ordering::SeqCst) {
            break;
        }
        let step = {
            let buffered = session.buffered.lock().unwrap();
            if buffered.len() < 4 {
                FrameStep::Need
            } else {
                let length =
                    u32::from_be_bytes([buffered[0], buffered[1], buffered[2], buffered[3]])
                        as usize;
                if !(9..=MAX_FRAME).contains(&length) {
                    FrameStep::Corrupt
                } else if buffered.len() < 4 + length {
                    FrameStep::Need
                } else {
                    FrameStep::Frame {
                        length,
                        frame: buffered[4..4 + length].to_vec(),
                    }
                }
            }
        };
        match step {
            FrameStep::Need => break,
            FrameStep::Corrupt => {
                teardown(
                    inner,
                    session,
                    RemoteError::lost("Corrupt frame from dpi-env"),
                )
                .await;
                return;
            }
            FrameStep::Frame { length, frame } => match parse_frame(&frame) {
                Ok((type_, id, json, payload)) => {
                    session.buffered.lock().unwrap().drain(..4 + length);
                    dispatch(session, type_, id, json, payload);
                }
                Err(()) => {
                    teardown(
                        inner,
                        session,
                        RemoteError::lost("Corrupt frame from dpi-env"),
                    )
                    .await;
                    return;
                }
            },
        }
    }
}

enum FrameStep {
    Need,
    Corrupt,
    Frame { length: usize, frame: Vec<u8> },
}

fn parse_frame(frame: &[u8]) -> Result<(u8, u64, Value, Vec<u8>), ()> {
    if frame.len() < 9 {
        return Err(());
    }
    let type_ = frame[0];
    let id = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as u64;
    let json_len = u32::from_be_bytes([frame[5], frame[6], frame[7], frame[8]]) as usize;
    if 9 + json_len > frame.len() {
        return Err(());
    }
    let json_bytes = &frame[9..9 + json_len];
    let parsed: Value = serde_json::from_slice(json_bytes).map_err(|_| ())?;
    if !parsed.is_object() {
        return Err(());
    }
    let payload = frame[9 + json_len..].to_vec();
    Ok((type_, id, parsed, payload))
}

fn dispatch(session: &Arc<Session>, type_: u8, id: u64, json: Value, payload: Vec<u8>) {
    let mut pending_map = session.pending.lock().unwrap();
    if type_ == EVENT {
        if let Some(pending) = pending_map.get_mut(&id) {
            if let Some(on_event) = &mut pending.on_event {
                on_event(json, payload);
            }
        }
        return;
    }
    if type_ != RESULT && type_ != ERROR {
        return;
    }
    let Some(pending) = pending_map.remove(&id) else {
        return;
    };
    let reply = if type_ == RESULT {
        Ok(Reply {
            json,
            payload,
            session: session.id,
        })
    } else {
        Err(RemoteError::from_fields(json))
    };
    let _ = pending.result_tx.send(reply);
}

async fn teardown(inner: &Arc<ConnectionInner>, session: &Arc<Session>, error: RemoteError) {
    if !session.live.swap(false, Ordering::SeqCst) {
        return; // already torn down
    }
    let pending: Vec<Pending> = session
        .pending
        .lock()
        .unwrap()
        .drain()
        .map(|(_, v)| v)
        .collect();
    {
        let mut current = inner.session.lock().await;
        if current.as_ref().is_some_and(|s| Arc::ptr_eq(s, session)) {
            *current = None;
        }
    }
    // Aborting the waiter drops the child, which `kill_on_drop` kills; a daemon that already exited has none.
    if let Some(waiter) = session.child_waiter.lock().unwrap().take() {
        waiter.abort();
    }
    for request in pending {
        let _ = request.result_tx.send(Err(error.clone()));
    }
}

async fn write_frame(
    session: &Arc<Session>,
    type_: u8,
    id: u64,
    json: &Value,
    payload: &[u8],
) -> std::io::Result<()> {
    if !session.live.load(Ordering::SeqCst) {
        return Ok(());
    }
    let data = frame(type_, id, json, payload);
    let mut stdin = session.stdin.lock().await;
    stdin.write_all(&data).await
}

/// Build a protocol frame. (Rust strings are always valid UTF-8, so no `wellFormed` lone-surrogate fixup is needed.)
pub fn frame(type_: u8, id: u64, json: &Value, payload: &[u8]) -> Vec<u8> {
    let body = serde_json::to_vec(json).unwrap_or_default();
    let length = 9 + body.len() + payload.len();
    let mut out = Vec::with_capacity(4 + length);
    out.extend_from_slice(&(length as u32).to_be_bytes());
    out.push(type_);
    out.extend_from_slice(&(id as u32).to_be_bytes());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out.extend_from_slice(payload);
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// `message` + last lines of `stderr`, with terminal escapes and control characters removed.
pub fn with_stderr(message: &str, stderr: &str) -> String {
    let normalized = stderr.replace("\r\n", "\n").replace('\r', "\n");
    let stripped = crate::ansi::strip_vt_control_characters(&normalized);
    let mut text = String::new();
    for ch in stripped.chars() {
        let code = ch as u32;
        if ch == '\n' || ch == '\t' || (code >= 0x20 && !(0x7f..=0x9f).contains(&code)) {
            text.push(ch);
        }
    }
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| line.trim_end().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return message.to_string();
    }
    let start = lines.len().saturating_sub(STDERR_TAIL_LINES);
    format!("{message}\nremote stderr:\n{}", lines[start..].join("\n"))
}

fn random_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout() {
        let json = serde_json::json!({ "op": "hello", "protocol": 1 });
        let body = serde_json::to_vec(&json).unwrap();
        let f = frame(1, 7, &json, b"payload");
        assert_eq!(&f[0..4], &((9 + body.len() + 7) as u32).to_be_bytes());
        assert_eq!(f[4], 1);
        assert_eq!(&f[5..9], &7u32.to_be_bytes());
        assert_eq!(&f[9..13], &(body.len() as u32).to_be_bytes());
        assert_eq!(&f[13..13 + body.len()], &body[..]);
        assert_eq!(&f[13 + body.len()..], b"payload");
    }

    #[test]
    fn parse_frame_roundtrip() {
        let json = serde_json::json!({ "a": 1 });
        let f = frame(2, 3, &json, b"xy");
        let body = &f[4..];
        let (t, id, parsed, payload) = parse_frame(body).unwrap();
        assert_eq!(t, 2);
        assert_eq!(id, 3);
        assert_eq!(parsed, json);
        assert_eq!(payload, b"xy");
    }
}
