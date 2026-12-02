// Sleeping that a caller can interrupt.
//
// `utils/sleep.ts`. The original starts a timer and rejects with `Error("Aborted")` when the signal
// fires. The port sleeps with `tokio::time::sleep` and races it against the cancellation flag; the
// flag has no waker, so the race polls it at [`CANCEL_POLL_INTERVAL`], which is the only structural
// difference (see [`crate::abort`]).
//
// A negative or non-finite delay is zero, as `setTimeout` treats one.

use dpi_ai_core::CancelToken;
use tokio::time::{Duration, sleep as tokio_sleep};

use crate::abort::wait_for_cancel;

/// The error an interrupted sleep reports: the original's `Error("Aborted")`, whose name is `Error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleepAborted;

impl SleepAborted {
    /// The error's name, which is what a caller should match on.
    #[must_use]
    pub fn name(&self) -> &'static str {
        "Error"
    }

    /// The error's message.
    #[must_use]
    pub fn message(&self) -> &'static str {
        "Aborted"
    }
}

impl std::fmt::Display for SleepAborted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for SleepAborted {}

/// Waits `ms` milliseconds, or returns early when `signal` is cancelled.
pub async fn sleep(ms: f64, signal: Option<&CancelToken>) -> Result<(), SleepAborted> {
    let duration = millis_to_duration(ms);
    let Some(signal) = signal else {
        tokio_sleep(duration).await;
        return Ok(());
    };
    if signal.is_cancelled() {
        return Err(SleepAborted);
    }
    tokio::select! {
        () = tokio_sleep(duration) => Ok(()),
        () = wait_for_cancel(signal) => Err(SleepAborted),
    }
}

/// Converts a millisecond count to a duration, treating anything that is not a positive finite
/// number as an immediate wake-up.
fn millis_to_duration(ms: f64) -> Duration {
    let positive = if ms > 0.0 { ms } else { 0.0 };
    if !positive.is_finite() {
        return Duration::ZERO;
    }
    Duration::from_secs_f64(positive / 1000.0)
}
