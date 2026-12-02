// Cancellation, the Rust equivalent of `AbortController`/`AbortSignal`.
//
// The original passes signals from callers into requests and from requests into transports. A
// `watch` channel carries the flag, so awaiting `cancelled()` after the abort still returns at
// once; the reason is kept beside it because `signal.reason` is what a cancellation notification's
// `reason` field carries.

use std::sync::{Arc, Mutex};

use tokio::sync::watch;

#[derive(Debug)]
struct Shared {
    flag: watch::Sender<bool>,
    reason: Mutex<Option<String>>,
}

/// Creates a signal and aborts it.
#[derive(Clone, Debug)]
pub struct AbortController {
    shared: Arc<Shared>,
}

impl Default for AbortController {
    fn default() -> Self {
        Self::new()
    }
}

impl AbortController {
    pub fn new() -> Self {
        let (flag, _) = watch::channel(false);
        Self {
            shared: Arc::new(Shared {
                flag,
                reason: Mutex::new(None),
            }),
        }
    }

    /// A handle to await or poll.
    pub fn signal(&self) -> AbortSignal {
        AbortSignal {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Abort, with the reason `signal.reason` reports. Later calls do nothing.
    pub fn abort(&self, reason: impl Into<String>) {
        let mut stored = self
            .shared
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *self.shared.flag.borrow() {
            return;
        }
        *stored = Some(reason.into());
        drop(stored);
        self.shared.flag.send_replace(true);
    }
}

/// The abort flag, awaited or polled.
#[derive(Clone, Debug)]
pub struct AbortSignal {
    shared: Arc<Shared>,
}

impl AbortSignal {
    /// A signal that never aborts.
    pub fn never() -> Self {
        AbortController::new().signal()
    }

    pub fn is_aborted(&self) -> bool {
        *self.shared.flag.borrow()
    }

    /// Resolves once the signal aborts, or at once if it already has.
    pub async fn cancelled(&self) {
        let mut receiver = self.shared.flag.subscribe();
        // `subscribe` sees the current value first, so a signal aborted before this call is caught
        // without a race against the send.
        if *receiver.borrow_and_update() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow_and_update() {
                return;
            }
        }
        // The sender was dropped without aborting: never fires.
        std::future::pending().await
    }

    /// The reason the signal aborted with.
    pub fn reason(&self) -> Option<String> {
        self.shared
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn aborting_wakes_a_waiter_and_keeps_the_reason() {
        let controller = AbortController::new();
        let signal = controller.signal();
        assert!(!signal.is_aborted());
        let waiter = {
            let signal = signal.clone();
            tokio::spawn(async move { signal.cancelled().await })
        };
        controller.abort("stop");
        waiter.await.expect("joined");
        assert!(signal.is_aborted());
        assert_eq!(signal.reason().as_deref(), Some("stop"));
    }

    #[tokio::test]
    async fn a_signal_aborted_before_the_wait_returns_at_once() {
        let controller = AbortController::new();
        controller.abort("early");
        controller.abort("later");
        let signal = controller.signal();
        signal.cancelled().await;
        assert_eq!(signal.reason().as_deref(), Some("early"));
    }
}
