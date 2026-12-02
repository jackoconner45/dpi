// Cancellation for one tool call, the Rust equivalent of the `AbortSignal` a tool receives.
//
// The original creates one `AbortController` per pending call and aborts it in `finish()`, which is
// what makes an unawaited call's promise reject and its record read `cancelled`. A `watch` channel
// carries the flag so that awaiting after the abort still returns immediately, and the reason keeps
// the message a tool may want to report.

use std::sync::{Arc, Mutex};

use tokio::sync::watch;

#[derive(Debug)]
struct Shared {
    flag: watch::Sender<bool>,
    reason: Mutex<Option<String>>,
}

/// Creates a call's cancellation flag.
#[derive(Clone, Debug)]
pub struct Canceller {
    shared: Arc<Shared>,
}

impl Default for Canceller {
    fn default() -> Self {
        Self::new()
    }
}

impl Canceller {
    /// A canceller that has not cancelled anything.
    pub fn new() -> Self {
        let (flag, _) = watch::channel(false);
        Self {
            shared: Arc::new(Shared {
                flag,
                reason: Mutex::new(None),
            }),
        }
    }

    /// The token a tool holds.
    pub fn token(&self) -> CancelToken {
        CancelToken {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Cancels the call. Later calls do nothing, so the first reason wins.
    pub fn cancel(&self, reason: impl Into<String>) {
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

/// The cancellation flag a tool observes.
#[derive(Clone, Debug)]
pub struct CancelToken {
    shared: Arc<Shared>,
}

impl CancelToken {
    /// A token that is never cancelled, for a tool called outside an execution.
    pub fn never() -> Self {
        Canceller::new().token()
    }

    /// Whether the call has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        *self.shared.flag.borrow()
    }

    /// Resolves once the call is cancelled, or at once if it already is.
    pub async fn cancelled(&self) {
        let mut receiver = self.shared.flag.subscribe();
        if *receiver.borrow_and_update() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow_and_update() {
                return;
            }
        }
        // The canceller was dropped without cancelling: never fires.
        std::future::pending().await
    }

    /// Why the call was cancelled.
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
    async fn cancelling_wakes_a_waiter_and_keeps_the_reason() {
        let canceller = Canceller::new();
        let token = canceller.token();
        assert!(!token.is_cancelled());
        let waiter = tokio::spawn({
            let token = token.clone();
            async move { token.cancelled().await }
        });
        canceller.cancel("script finished");
        waiter.await.expect("joined");
        assert!(token.is_cancelled());
        assert_eq!(token.reason().as_deref(), Some("script finished"));
    }

    #[tokio::test]
    async fn a_token_cancelled_before_the_wait_returns_at_once() {
        let canceller = Canceller::new();
        canceller.cancel("early");
        canceller.cancel("late");
        let token = canceller.token();
        token.cancelled().await;
        assert_eq!(token.reason().as_deref(), Some("early"));
    }
}
