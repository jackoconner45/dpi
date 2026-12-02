// `openProcess` + `RemoteProcess`, mirroring `packages/env/src/process.ts`.
//
// A program running with plain pipes in a dpi-env daemon, for protocols on stdin/stdout. It ends when the program
// exits, `close()` kills it, or the connection is lost (the daemon then kills it). When the program exits, the daemon
// kills whatever it started in its process group. Requires a daemon feature `process`.
//
// `exited` in the original is a `Promise<number>`; here [`RemoteProcess::exited`] reads a shared result completed by
// a background task (`Result<i32, RemoteError>`), awaitable any number of times.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::cancellation::{Cancellation, CancellationController};
use crate::connection::{Connection, Json, RemoteError, RequestOptions};

/// Input larger than this goes to the daemon in several writes; frames are at most 16 MiB.
const WRITE_CHUNK: usize = 1024 * 1024;

/// `ProcessOptions`.
pub struct ProcessOptions {
    /// Working directory of the program; it must exist.
    pub cwd: String,
    /// Program and arguments, run directly without a shell.
    pub argv: Vec<String>,
    /// Added to the daemon's environment, or the whole environment with `inherit_env: false`.
    pub env: Option<std::collections::BTreeMap<String, String>>,
    /// `inherit_env`.
    pub inherit_env: Option<bool>,
    /// The program's stdout, raw bytes in order.
    pub on_stdout: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
    /// The program's stderr, raw bytes in order.
    pub on_stderr: Option<Arc<dyn Fn(Vec<u8>) + Send + Sync>>,
}

/// A program running with plain pipes in a dpi-env daemon.
#[derive(Clone)]
pub struct RemoteProcess {
    /// Process id on the remote system.
    pub pid: u32,
    id: u64,
    session: u64,
    abort: CancellationController,
    exited_rx: watch::Receiver<Option<Result<i32, RemoteError>>>,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<(String, Json, Vec<u8>, u64, u64)>,
}

impl RemoteProcess {
    /// Write to the program's stdin, in order; once stdin is closed or the program ended, input is dropped.
    pub fn write(&self, data: &[u8]) {
        for chunk in data.chunks(WRITE_CHUNK.max(1)) {
            self.request("processWrite", chunk.to_vec());
        }
    }

    /// Write a UTF-8 string.
    pub fn write_str(&self, text: &str) {
        self.write(text.as_bytes());
    }

    /// Close the program's stdin after the input written before it.
    pub fn close_stdin(&self) {
        self.request("processCloseStdin", Vec::new());
    }

    /// Kill the program and its process group.
    pub fn close(&self) {
        self.abort.abort();
    }

    /// The exit code; rejects with the daemon's error, `aborted` after `close()`.
    pub async fn exited(&self) -> Result<i32, RemoteError> {
        let mut rx = self.exited_rx.clone();
        loop {
            if let Some(result) = rx.borrow_and_update().clone() {
                return result;
            }
            if rx.changed().await.is_err() {
                if let Some(result) = self.exited_rx.borrow().clone() {
                    return result;
                }
                return Err(RemoteError::closed());
            }
        }
    }

    fn request(&self, op: &str, payload: Vec<u8>) {
        let mut json = Json::new();
        json.insert("target".to_string(), Value::from(self.id));
        // ordered: drained by one background task (keystrokes/protocol never swap)
        let _ = self
            .cmd_tx
            .send((op.to_string(), json, payload, self.id, self.session));
    }
}

struct StartedInfo {
    id: u64,
    session: u64,
    pid: u32,
}

/// Start a program with plain pipes in the daemon behind `connection`. Fails with `not_supported` when the daemon
/// was released before the `process` operation.
pub async fn open_process(
    connection: Arc<Connection>,
    options: ProcessOptions,
) -> Result<RemoteProcess, RemoteError> {
    let info = connection.info(None).await?;
    if !info
        .features
        .as_deref()
        .is_some_and(|f| f.iter().any(|s| s == "process"))
    {
        return Err(RemoteError::from_fields(serde_json::json!({
            "code": "not_supported", "message": "The dpi-env daemon cannot run processes; update it"
        })));
    }
    let abort = CancellationController::new();
    let cancellation: Cancellation = abort.cancellation();
    let (exited_tx, exited_rx) = watch::channel(None::<Result<i32, RemoteError>>);
    let exited_tx = Arc::new(exited_tx);
    let (started_tx, mut started_rx) = mpsc::channel::<StartedInfo>(1);
    let request_slot: Arc<std::sync::Mutex<Option<(u64, u64)>>> =
        Arc::new(std::sync::Mutex::new(None));

    let on_stdout = Arc::clone(&options.on_stdout);
    let on_stderr = options.on_stderr.clone();
    let slot = Arc::clone(&request_slot);
    let started_tx_cb = started_tx.clone();

    let mut json = Json::new();
    json.insert("cwd".to_string(), Value::from(options.cwd.clone()));
    json.insert("argv".to_string(), Value::from(options.argv.clone()));
    if let Some(env) = &options.env {
        json.insert(
            "env".to_string(),
            serde_json::to_value(env).unwrap_or(Value::Null),
        );
    }
    if let Some(inherit) = options.inherit_env {
        json.insert("inheritEnv".to_string(), Value::from(inherit));
    }

    let connection2 = Arc::clone(&connection);
    let exited_tx2 = Arc::clone(&exited_tx);
    let slot2 = Arc::clone(&request_slot);
    let req_options = RequestOptions {
        cancellation: Some(cancellation),
        on_start: Some(Box::new(move |id, session| {
            *slot.lock().unwrap() = Some((id, session));
        })),
        on_event: Some(Box::new(move |event, payload| {
            if event.get("kind").and_then(Value::as_str) == Some("output") {
                if event.get("stream").and_then(Value::as_str) == Some("stderr") {
                    if let Some(cb) = &on_stderr {
                        cb(payload);
                    }
                } else {
                    on_stdout(payload);
                }
            } else if event.get("kind").and_then(Value::as_str) == Some("started") {
                if let Some((id, session)) = *slot2.lock().unwrap() {
                    let pid = event.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let _ = started_tx_cb.try_send(StartedInfo { id, session, pid });
                }
            }
        })),
        ..RequestOptions::default()
    };

    // ordered command drainer
    let (cmd_tx, mut cmd_rx) =
        tokio::sync::mpsc::unbounded_channel::<(String, Json, Vec<u8>, u64, u64)>();
    {
        let conn = Arc::clone(&connection);
        tokio::spawn(async move {
            while let Some((op, json, payload, _id, session)) = cmd_rx.recv().await {
                let has_payload = !payload.is_empty();
                let options = RequestOptions {
                    session: Some(session),
                    payload: if has_payload { Some(payload) } else { None },
                    ..RequestOptions::default()
                };
                let _ = conn.request(&op, json, options).await;
            }
        });
    }
    tokio::spawn(async move {
        let result = connection2.request("process", json, req_options).await;
        let exit = match result {
            Ok(reply) => Ok(reply
                .json
                .get("exitCode")
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32),
            Err(e) => Err(e),
        };
        let _ = exited_tx2.send(Some(exit));
    });

    // Failing before it started rejects the open; afterwards, `exited` carries it.
    drop(started_tx);
    match started_rx.recv().await {
        Some(StartedInfo { id, session, pid }) => Ok(RemoteProcess {
            pid,
            id,
            session,
            abort,
            exited_rx,
            cmd_tx,
        }),
        None => {
            // request finished before `started`; check `exited`
            let mut rx = exited_rx.clone();
            match rx.borrow_and_update().clone() {
                Some(Err(e)) => Err(e),
                _ => Err(RemoteError::closed()),
            }
        }
    }
}
