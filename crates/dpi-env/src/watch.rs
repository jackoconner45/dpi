// `RemoteWatcher`, mirroring `packages/env/src/watch.ts`.
//
// A watcher running in the daemon. When the connection is lost, it is opened again once the connection can be started
// again, and reports `overflow`: changes in between were not seen. A throwing `onChange` must not stop watching.
//
// The original is event-driven over `Promise`s; here `open` spawns a background `watch` request task (`tokio::spawn`,
// `Send + Sync` callback). `open` returns once coverage is established (`ready`); the request task keeps running.
// Reconnect backoff uses `tokio::time::sleep`; `stop` aborts the per-watch cancellation and wakes the sleeper.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chord::Context;
use serde_json::Value;

use crate::cancellation::CancellationController;
use crate::connection::{Connection, Json, RequestOptions, is_connection_lost};
use crate::durable::{
    FileChange, FileError, FileErrorCode, FileWatcher, OnChange, WatchMode, WatchTarget,
};
use crate::errors::to_file_error;

/// `RemoteWatchOptions`.
#[derive(Clone, Debug, Default)]
pub struct RemoteWatchOptions {
    /// Force a mode; by default Windows and non-reporting file systems poll.
    pub mode: Option<WatchMode>,
    /// Interval between snapshots in `polling` mode; default 2000 ms.
    pub poll_interval_ms: Option<u64>,
    /// Most directories one watcher covers; default 10,000.
    pub max_directories: Option<u64>,
}

const RECONNECT_FIRST: Duration = Duration::from_millis(1000);
const RECONNECT_MAX: Duration = Duration::from_millis(30_000);

/// A watcher running in the daemon.
pub struct RemoteWatcher {
    shared: Arc<Shared>,
}

struct Shared {
    connection: Arc<Connection>,
    targets: Vec<WatchTarget>,
    on_change: OnChange,
    options: RemoteWatchOptions,
    mode: std::sync::Mutex<WatchMode>,
    stopped: AtomicBool,
    controller: CancellationController,
    wake: tokio::sync::Notify,
}

impl RemoteWatcher {
    /// Watch `targets` (resolved paths); fails like `NodeFileWatcher.open` if coverage cannot be established.
    pub async fn open(
        connection: Arc<Connection>,
        targets: Vec<WatchTarget>,
        on_change: OnChange,
        options: RemoteWatchOptions,
    ) -> Result<RemoteWatcher, FileError> {
        let shared = Arc::new(Shared {
            connection,
            targets,
            on_change,
            options,
            mode: std::sync::Mutex::new(WatchMode::Native),
            stopped: AtomicBool::new(false),
            controller: CancellationController::new(),
            wake: tokio::sync::Notify::new(),
        });
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<(), FileError>>();
        let shared2 = Arc::clone(&shared);
        tokio::spawn(async move {
            run(shared2, ready_tx).await;
        });
        match ready_rx.await {
            Ok(Ok(())) => Ok(RemoteWatcher { shared }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(FileError::simple(
                FileErrorCode::Unknown,
                "watcher failed to start",
            )),
        }
    }

    /// `native` / `polling`.
    pub fn mode(&self) -> WatchMode {
        *self.shared.mode.lock().unwrap()
    }
}

async fn run(shared: Arc<Shared>, ready_tx: tokio::sync::oneshot::Sender<Result<(), FileError>>) {
    let mut ready_tx = Some(ready_tx);
    let mut delay = RECONNECT_FIRST;
    let mut reconnect = false;
    loop {
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        match establish_once(&shared, ready_tx.take(), reconnect).await {
            Establish::ConnectionLost => {
                if shared.stopped.load(Ordering::SeqCst) {
                    return;
                }
                let sleep = tokio::time::sleep(delay);
                tokio::select! { _ = sleep => {}, _ = shared.wake.notified() => {} }
                if shared.stopped.load(Ordering::SeqCst) {
                    return;
                }
                delay = (delay * 2).min(RECONNECT_MAX);
                reconnect = true;
            }
            Establish::Failed(e) => {
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Err(e.clone()));
                } else {
                    deliver(&shared, FileChange::Failed { error: e });
                }
                shared.stopped.store(true, Ordering::SeqCst);
                return;
            }
            Establish::Ready => return,
        }
    }
}

enum Establish {
    Ready,
    ConnectionLost,
    Failed(FileError),
}

/// Send one `watch` request; deliver changes; signal `ready`. Returns when the request ends.
async fn establish_once(
    shared: &Arc<Shared>,
    ready_tx: Option<tokio::sync::oneshot::Sender<Result<(), FileError>>>,
    reconnect: bool,
) -> Establish {
    type ReadyCell =
        Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Result<(), FileError>>>>>;
    let ready_cell: ReadyCell = Arc::new(std::sync::Mutex::new(ready_tx));
    let ready_cell_cb = Arc::clone(&ready_cell);
    let shared_cb = Arc::clone(shared);

    let targets: Vec<Value> = shared
        .targets
        .iter()
        .map(|t| {
            serde_json::json!({
                "path": t.path,
                "recursive": t.recursive,
                "exclude": { "hidden": t.exclude.hidden, "names": t.exclude.names },
            })
        })
        .collect();
    let mut json = Json::new();
    json.insert("targets".to_string(), Value::from(targets));
    if let Some(mode) = &shared.options.mode {
        json.insert("mode".to_string(), Value::from(mode.as_str()));
    }
    if let Some(ms) = shared.options.poll_interval_ms {
        json.insert("pollIntervalMs".to_string(), Value::from(ms));
    }
    if let Some(n) = shared.options.max_directories {
        json.insert("maxDirectories".to_string(), Value::from(n));
    }

    let cancellation = shared.controller.cancellation();
    let options = RequestOptions {
        cancellation: Some(cancellation),
        on_event: Some(Box::new(move |event: Value, _payload: Vec<u8>| {
            let kind = event.get("kind").and_then(Value::as_str).unwrap_or("");
            match kind {
                "ready" => {
                    *shared_cb.mode.lock().unwrap() =
                        if event.get("mode").and_then(Value::as_str) == Some("polling") {
                            WatchMode::Polling
                        } else {
                            WatchMode::Native
                        };
                    if let Some(tx) = ready_cell_cb.lock().unwrap().take() {
                        let _ = tx.send(Ok(()));
                    }
                    if reconnect {
                        deliver(&shared_cb, FileChange::Overflow); // changes while disconnected were not seen
                    }
                }
                "change" => {
                    if event.get("mode").and_then(Value::as_str) == Some("polling") {
                        *shared_cb.mode.lock().unwrap() = WatchMode::Polling;
                    }
                    if event.get("overflow") == Some(&Value::Bool(true)) {
                        deliver(&shared_cb, FileChange::Overflow);
                    } else {
                        let paths: Vec<String> = event
                            .get("paths")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                    .collect()
                            })
                            .unwrap_or_default();
                        deliver(&shared_cb, FileChange::Paths { paths });
                    }
                }
                "error" => {
                    let code =
                        if event.get("code").and_then(Value::as_str) == Some("permission_denied") {
                            FileErrorCode::PermissionDenied
                        } else {
                            FileErrorCode::Invalid
                        };
                    let message = event
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    deliver(
                        &shared_cb,
                        FileChange::Failed {
                            error: FileError::simple(code, message),
                        },
                    );
                    shared_cb.stopped.store(true, Ordering::SeqCst);
                }
                _ => {}
            }
        })),
        ..RequestOptions::default()
    };

    let result = shared.connection.request("watch", json, options).await;
    match result {
        Ok(_) => Establish::Ready,
        Err(remote) => {
            if shared.stopped.load(Ordering::SeqCst) {
                Establish::Ready
            } else if is_connection_lost(&remote) {
                Establish::ConnectionLost
            } else {
                Establish::Failed(to_file_error(&remote, None))
            }
        }
    }
}

fn deliver(shared: &Arc<Shared>, change: FileChange) {
    if shared.stopped.load(Ordering::SeqCst) {
        return;
    }
    // A throwing callback must not stop watching.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (shared.on_change)(change)));
}

#[async_trait(?Send)]
impl FileWatcher for RemoteWatcher {
    fn mode(&self) -> WatchMode {
        RemoteWatcher::mode(self)
    }

    async fn stop(&self, _context: &Context) {
        if self.shared.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.shared.wake.notify_waiters();
        self.shared.controller.abort();
    }
}

impl std::fmt::Debug for RemoteWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteWatcher").finish()
    }
}
