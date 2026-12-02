// The clocks a run reads.
//
// The original reads two: `Date.now()` for every timestamp it writes (a tool-change system message, a
// tool result, the synthetic failure message, a `prompt()` user message), and `performance.now()` for
// a tool call's `durationMs`. Both are host state, and `docs/PLAN.md` says the host owns the clock:
// no thread and no reading of the environment hides inside the library.
//
// So a run takes a [`Clock`]. [`HostClock`] is the original's behaviour; [`FrozenClock`] is what a
// test and the oracle use, because a fixture that recorded real timestamps would never compare. A
// frozen clock makes every duration `0`, which is exactly what the original produces when
// `performance.now` is patched to a constant - and that is how the oracle records it.
//
// Two clocks and not one, for the reason `dpi_ai_core::StreamTiming` documents: a duration must not be
// derived from a clock that can jump backwards.

use std::sync::OnceLock;
use std::time::Instant;

use dpi_ai_core::JsNumber;

/// The time source a run uses.
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// Wall-clock milliseconds since the Unix epoch, comparable to a message's `timestamp`.
    fn now_epoch_ms(&self) -> JsNumber;

    /// A monotonic reading in milliseconds, only ever subtracted from another reading of itself.
    fn now_monotonic_ms(&self) -> f64;
}

/// The host's clocks: `SystemTime` for the epoch reading, `Instant` for the duration.
#[derive(Clone, Copy, Debug, Default)]
pub struct HostClock;

impl Clock for HostClock {
    fn now_epoch_ms(&self) -> JsNumber {
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        JsNumber::new(since_epoch.as_secs_f64() * 1000.0)
    }

    fn now_monotonic_ms(&self) -> f64 {
        // `Instant` has no epoch of its own, so this anchors on a process-wide start. The value is
        // only ever subtracted from another reading of the same clock.
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        ORIGIN.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
    }
}

/// A clock that always answers the same values, for a test or the oracle.
#[derive(Clone, Copy, Debug)]
pub struct FrozenClock {
    epoch_ms: f64,
    monotonic_ms: f64,
}

impl FrozenClock {
    /// A clock frozen at the given epoch reading, with a monotonic reading of `0`.
    #[must_use]
    pub fn at(epoch_ms: f64) -> Self {
        Self {
            epoch_ms,
            monotonic_ms: 0.0,
        }
    }

    /// A clock frozen at both readings, for a case that needs a non-zero duration origin.
    #[must_use]
    pub fn with_monotonic(epoch_ms: f64, monotonic_ms: f64) -> Self {
        Self {
            epoch_ms,
            monotonic_ms,
        }
    }
}

impl Clock for FrozenClock {
    fn now_epoch_ms(&self) -> JsNumber {
        JsNumber::new(self.epoch_ms)
    }

    fn now_monotonic_ms(&self) -> f64 {
        self.monotonic_ms
    }
}

/// Rounds a duration the way `Math.round` does, which is not `f64::round` for a negative `.5`.
///
/// `Math.round(-0.5)` is `-0` (and prints `0`), while `f64::round(-0.5)` is `-1`. A duration is
/// never negative here, but `#time` guards with `Math.max(0, ...)` for a clock that went backwards,
/// so the difference is reachable through a caller-supplied clock.
#[must_use]
pub fn round_like_math_round(value: f64) -> f64 {
    (value + 0.5).floor()
}
