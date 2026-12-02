// `openTerminal` + `RemoteTerminal`, mirroring `packages/env/src/terminal.ts`.
//
// A program running in a pseudo-terminal of a dpi-env daemon. It ends when the program exits, `close()` kills it, or
// the connection is lost (the daemon then kills it). `exited` is a shared result like `RemoteProcess::exited`.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::cancellation::CancellationController;
use crate::connection::{Connection, Json, RemoteError, RequestOptions};

/// Input larger than this goes to the daemon in several writes; frames are at most 16 MiB.
const WRITE_CHUNK: usize = 1024 * 1024;

/// `TerminalOptions`.
pub struct TerminalOptions {
    /// Working directory of the program; it must exist.
    pub cwd: String,
    /// Program and arguments. Default: the user's shell as a login shell.
    pub argv: Option<Vec<String>>,
    /// Added to the daemon's environment, or the whole environment with `inherit_env: false`. Set `TERM` here.
    pub env: Option<std::collections::BTreeMap<String, String>>,
    /// `inherit_env`.
    pub inherit_env: Option<bool>,
    /// Terminal width.
    pub cols: u16,
    /// Terminal height.
    pub rows: u16,
    /// The terminal's raw output, in order.
    pub on_data: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
}

/// The foreground job of a terminal: its process group id, and its leader's name if the system tells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalForeground {
    /// Process group id.
    pub pid: u32,
    /// Leader's name, if known.
    pub name: Option<String>,
}

/// A program running in a pseudo-terminal of a dpi-env daemon.
#[derive(Clone)]
pub struct RemoteTerminal {
    /// Process id on the remote system.
    pub pid: u32,
    id: u64,
    session: u64,
    abort: CancellationController,
    exited_rx: watch::Receiver<Option<Result<i32, RemoteError>>>,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<TerminalCommand>,
}

/// One request written in call order: a reply channel is set only where the caller awaits an answer
/// (`foreground`), so writes, a resize and a foreground query cannot overtake one another.
type TerminalCommand = (
    String,
    Json,
    Vec<u8>,
    u64,
    Option<tokio::sync::oneshot::Sender<Result<crate::connection::Reply, RemoteError>>>,
);

impl RemoteTerminal {
    /// Send input; once the terminal has ended, input is dropped.
    pub fn write(&self, data: &[u8]) {
        for chunk in data.chunks(WRITE_CHUNK.max(1)) {
            self.request("ptyWrite", chunk.to_vec());
        }
    }

    /// Write a UTF-8 string.
    pub fn write_str(&self, text: &str) {
        self.write(text.as_bytes());
    }

    /// Change the size; the program receives `SIGWINCH`.
    pub fn resize(&self, cols: u16, rows: u16) {
        let mut json = Json::new();
        json.insert("cols".to_string(), Value::from(cols));
        json.insert("rows".to_string(), Value::from(rows));
        self.request_json("ptyResize", json, Vec::new());
    }

    /// Kill the program and everything in its session.
    pub fn close(&self) {
        self.abort.abort();
    }

    /// The job in the terminal's foreground when it is not the program itself. `None` while the program is in front.
    pub async fn foreground(&self) -> Result<Option<TerminalForeground>, RemoteError> {
        let mut json = Json::new();
        json.insert("target".to_string(), Value::from(self.id));
        // Queued like a write so it is written after the input and resizes issued before it, as the
        // original's synchronous `request` calls are.
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let _ = self.cmd_tx.send((
            "ptyForeground".to_string(),
            json,
            Vec::new(),
            self.session,
            Some(reply_tx),
        ));
        let reply = reply_rx.await.map_err(|_| RemoteError::closed())??;
        let foreground = reply.json.get("foreground").cloned().unwrap_or(Value::Null);
        if foreground.is_null() {
            return Ok(None);
        }
        let pid = foreground.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
        let name = foreground
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        Ok(Some(TerminalForeground { pid, name }))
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
        self.request_json(op, Json::new(), payload);
    }

    fn request_json(&self, op: &str, mut json: Json, payload: Vec<u8>) {
        json.insert("target".to_string(), Value::from(self.id));
        let _ = self
            .cmd_tx
            .send((op.to_string(), json, payload, self.session, None));
    }
}

struct StartedInfo {
    id: u64,
    session: u64,
    pid: u32,
}

/// Start a program in a new pseudo-terminal of the daemon behind `connection`.
pub async fn open_terminal(
    connection: Arc<Connection>,
    options: TerminalOptions,
) -> Result<RemoteTerminal, RemoteError> {
    let abort = CancellationController::new();
    let cancellation = abort.cancellation();
    let (exited_tx, exited_rx) = watch::channel(None::<Result<i32, RemoteError>>);
    let exited_tx = Arc::new(exited_tx);
    let (started_tx, mut started_rx) = mpsc::channel::<StartedInfo>(1);
    let request_slot: Arc<std::sync::Mutex<Option<(u64, u64)>>> =
        Arc::new(std::sync::Mutex::new(None));

    let on_data = Arc::clone(&options.on_data);
    let slot = Arc::clone(&request_slot);
    let started_tx_cb = started_tx.clone();

    let mut json = Json::new();
    json.insert("cwd".to_string(), Value::from(options.cwd.clone()));
    if let Some(argv) = &options.argv {
        json.insert("argv".to_string(), Value::from(argv.clone()));
    }
    if let Some(env) = &options.env {
        json.insert(
            "env".to_string(),
            serde_json::to_value(env).unwrap_or(Value::Null),
        );
    }
    if let Some(inherit) = options.inherit_env {
        json.insert("inheritEnv".to_string(), Value::from(inherit));
    }
    json.insert("cols".to_string(), Value::from(options.cols));
    json.insert("rows".to_string(), Value::from(options.rows));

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
                on_data(payload);
            } else if event.get("kind").and_then(Value::as_str) == Some("started") {
                if let Some((id, session)) = *slot2.lock().unwrap() {
                    let pid = event.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let _ = started_tx_cb.try_send(StartedInfo { id, session, pid });
                }
            }
        })),
        ..RequestOptions::default()
    };

    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<TerminalCommand>();
    {
        let conn = Arc::clone(&connection);
        tokio::spawn(async move {
            while let Some((op, json, payload, session, reply_tx)) = cmd_rx.recv().await {
                let has_payload = !payload.is_empty();
                let options = RequestOptions {
                    session: Some(session),
                    payload: if has_payload { Some(payload) } else { None },
                    ..RequestOptions::default()
                };
                let result = conn.request(&op, json, options).await;
                if let Some(reply_tx) = reply_tx {
                    let _ = reply_tx.send(result);
                }
            }
        });
    }
    tokio::spawn(async move {
        let result = connection2.request("pty", json, req_options).await;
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

    drop(started_tx);
    match started_rx.recv().await {
        Some(StartedInfo { id, session, pid }) => Ok(RemoteTerminal {
            pid,
            id,
            session,
            abort,
            exited_rx,
            cmd_tx,
        }),
        None => {
            let mut rx = exited_rx.clone();
            match rx.borrow_and_update().clone() {
                Some(Err(e)) => Err(e),
                _ => Err(RemoteError::closed()),
            }
        }
    }
}
