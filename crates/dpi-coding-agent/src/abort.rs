// Stopping work when the caller cancels, without a DOM `AbortSignal`.
//
// `utils/abort.ts`. The original races a promise against an `AbortSignal`: when the signal fires, the
// caller stops waiting immediately while the abandoned operation settles on its own. The workspace's
// [`CancelToken`] is the same one-way flag, but it has no listener registry and no waker, so a race
// can only observe it by polling. That is the one structural difference; everything a caller can see
// is the same: a cancelled race returns [`Aborted`] and the work is abandoned.
//
// ## The reason
//
// The original rejects with `signal.reason`, or with an `AbortError` reading "The operation was
// aborted" when the signal carries none. `CancelToken` carries no reason, so that fallback is the
// only answer this side can give; a Node `AbortController`'s default reason says "This operation was
// aborted" instead, and a caller that matches on the text rather than on [`Aborted::name`] will see
// that difference.
//
// ## What abandonment means
//
// A JavaScript promise cannot be cancelled: the original attaches a `.catch()` and returns. A Rust
// future is inert, and dropping it stops the work rather than letting it run on. Both stop the
// caller from waiting, which is what the function promises; the difference is that this side actually
// cancels the abandoned work instead of leaving it to finish unseen.

use std::future::Future;

use dpi_ai_core::CancelToken;
use tokio::time::{Duration, sleep};

/// How long a wait between two looks at the cancellation flag.
///
/// The flag has no waker, so a wait must poll it. Ten milliseconds is below the latency any of the
/// ported callers report and costs a timer wake-up only while a wait is actually pending.
pub const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The error an aborted operation reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aborted;

impl Aborted {
    /// The error's name, which is what a caller should match on.
    #[must_use]
    pub fn name(&self) -> &'static str {
        "AbortError"
    }

    /// The message the original's fallback `AbortError` carries.
    #[must_use]
    pub fn message(&self) -> &'static str {
        "The operation was aborted"
    }
}

impl std::fmt::Display for Aborted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for Aborted {}

/// The signal a call uses: the caller's, or one that is never cancelled.
#[must_use]
pub fn operation_signal(signal: Option<&CancelToken>) -> CancelToken {
    match signal {
        Some(signal) => signal.clone(),
        None => CancelToken::new(),
    }
}

/// Waits for `operation` while the caller may stop waiting by cancelling `signal`.
///
/// With no signal the operation is simply awaited. When the signal is already cancelled the
/// operation is never polled, and when it fires during the wait it is dropped: see the module note
/// on what abandonment means.
pub async fn race_with_abort_signal<T, F>(
    operation: F,
    signal: Option<&CancelToken>,
) -> Result<T, Aborted>
where
    F: Future<Output = T>,
{
    let Some(signal) = signal else {
        return Ok(operation.await);
    };
    if signal.is_cancelled() {
        return Err(Aborted);
    }
    tokio::select! {
        value = operation => Ok(value),
        () = wait_for_cancel(signal) => Err(Aborted),
    }
}

/// Resolves when `signal` is cancelled, polling the flag because it has no waker.
pub async fn wait_for_cancel(signal: &CancelToken) {
    while !signal.is_cancelled() {
        sleep(CANCEL_POLL_INTERVAL).await;
    }
}
