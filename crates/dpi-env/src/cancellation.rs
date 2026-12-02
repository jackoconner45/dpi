// `AbortController`/`AbortSignal`, the `RequestOptions.signal` of `Connection`.
//
// The original passes a platform `AbortSignal`; `chord::AbortSignal` is the pi-durable-side cancellation for
// `Context`. [`Connection::request`](crate::connection::Connection::request) needs a `Send + Sync` token it can move
// into a background task, which `chord::AbortSignal` (`Rc`) is not, so this crate re-creates cancellation here (the
// same shape dpi-mcp uses). [`Cancellation::from_chord`] bridges a `chord::AbortSignal` into one.
//
// A `watch` channel carries the flag, so awaiting [`Cancellation::cancelled`] after `abort` returns at once.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chord::AbortSignal as ChordAbortSignal;
use tokio::sync::{Notify, watch};

/// Creates a cancellation token and aborts it. `AbortController`.
#[derive(Clone, Debug)]
pub struct CancellationController {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    aborted: AtomicBool,
    notify: Notify,
    watch_tx: watch::Sender<bool>,
}

impl Default for CancellationController {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationController {
    /// A controller whose token is not aborted.
    pub fn new() -> CancellationController {
        let (watch_tx, _) = watch::channel(false);
        CancellationController {
            inner: Arc::new(Inner {
                aborted: AtomicBool::new(false),
                notify: Notify::new(),
                watch_tx,
            }),
        }
    }

    /// The token.
    pub fn cancellation(&self) -> Cancellation {
        Cancellation {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Abort. Later calls do nothing.
    pub fn abort(&self) {
        self.cancellation().abort();
    }
}

/// `AbortSignal`.
#[derive(Clone, Debug)]
pub struct Cancellation {
    inner: Arc<Inner>,
}

impl Cancellation {
    /// A token that is not aborted.
    pub fn new() -> Cancellation {
        CancellationController::new().cancellation()
    }

    /// Whether aborted.
    pub fn aborted(&self) -> bool {
        self.inner.aborted.load(Ordering::SeqCst)
    }

    /// Abort. Later calls do nothing.
    pub fn abort(&self) {
        if self.inner.aborted.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner.notify.notify_waiters();
        self.inner.watch_tx.send_replace(true);
    }

    /// A future resolving once aborted (immediately if already aborted).
    pub async fn cancelled(&self) {
        if self.aborted() {
            return;
        }
        let mut rx = self.inner.watch_tx.subscribe();
        let _ = rx.changed().await;
    }

    /// Bridge a `chord::AbortSignal` into a `Cancellation` (a chord listener forwards aborts).
    pub fn from_chord(signal: &ChordAbortSignal) -> Cancellation {
        let cancellation = Cancellation::new();
        if signal.aborted() {
            cancellation.abort();
            return cancellation;
        }
        let target = cancellation.clone();
        signal.add_listener(std::rc::Rc::new(move || target.abort()));
        cancellation
    }
}

impl Default for Cancellation {
    fn default() -> Self {
        Self::new()
    }
}
