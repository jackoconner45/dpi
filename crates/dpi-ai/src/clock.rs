// The clocks a request path reads.
//
// The original reads two: `Date.now()` for message timestamps and `performance.now()` for durations.
// Reading them directly would make a recorded request body and a recorded message unpinnable, and
// `docs/PLAN.md` forbids the library from owning the clock, so both are a value here.
//
// A provider needs the epoch clock for one thing: `AssistantMessage.timestamp`, and the tool-call ids
// some adapters derive from it. Nothing else in a request body depends on wall-clock time, which is
// why an oracle can record a body exactly once the clock is pinned.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use dpi_ai_core::JsNumber;

/// The two readings a provider takes.
///
/// Held as `Arc<dyn Fn>` rather than bare function pointers so a caller can pin a clock with its own
/// state ([`FixedClock`]) or derive one from the host; the `Arc` costs one allocation per options
/// struct, not per reading.
#[derive(Clone)]
pub struct Clock {
    epoch_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    monotonic_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl Clock {
    /// The host's clocks: `SystemTime` for the epoch reading, `Instant` for the duration.
    #[must_use]
    pub fn host() -> Self {
        Self {
            epoch_ms: Arc::new(host_epoch_ms),
            monotonic_ms: Arc::new(host_monotonic_ms),
        }
    }

    /// A clock built from two readings.
    #[must_use]
    pub fn from_fns(
        epoch_ms: impl Fn() -> f64 + Send + Sync + 'static,
        monotonic_ms: impl Fn() -> f64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            epoch_ms: Arc::new(epoch_ms),
            monotonic_ms: Arc::new(monotonic_ms),
        }
    }

    /// `Date.now()`.
    #[must_use]
    pub fn now(&self) -> JsNumber {
        JsNumber::new(self.now_ms())
    }

    /// `Date.now()`, as a plain float, for arithmetic the original does before stamping.
    #[must_use]
    pub fn now_ms(&self) -> f64 {
        (self.epoch_ms)()
    }

    /// `performance.now()`.
    #[must_use]
    pub fn monotonic_ms(&self) -> f64 {
        (self.monotonic_ms)()
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::host()
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Clock")
    }
}

impl PartialEq for Clock {
    /// Two clocks are equal when they are the same two readings, which is what makes a recorded
    /// options struct comparable.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.epoch_ms, &other.epoch_ms)
            && Arc::ptr_eq(&self.monotonic_ms, &other.monotonic_ms)
    }
}

/// A pinned clock whose reading a caller can move.
///
/// A provider's ids embed a timestamp, so pinning the clock is what lets an oracle compare them. The
/// reading lives in an `Arc<AtomicI64>` so the [`Clock`] can outlive the handle that moves it.
#[derive(Clone, Debug)]
pub struct FixedClock {
    now: Arc<AtomicI64>,
}

impl FixedClock {
    /// A pinned clock at `milliseconds`.
    ///
    /// The reading is rounded to a whole millisecond, which is what `Date.now()` returns.
    #[must_use]
    pub fn new(milliseconds: f64) -> Self {
        Self {
            now: Arc::new(AtomicI64::new(milliseconds.round() as i64)),
        }
    }

    /// Moves the pin.
    pub fn set(&self, milliseconds: f64) {
        self.now
            .store(milliseconds.round() as i64, Ordering::Relaxed);
    }

    /// The [`Clock`] reading this pin, for both its epoch and its monotonic reading.
    ///
    /// Sharing one value between the two is harmless: a provider only ever subtracts one monotonic
    /// reading from another, so any constant works, and using the epoch value keeps a recorded
    /// `timestamp` and a recorded duration in one obvious place.
    #[must_use]
    pub fn clock(&self) -> Clock {
        let epoch = Arc::clone(&self.now);
        let monotonic = Arc::clone(&self.now);
        Clock::from_fns(
            move || epoch.load(Ordering::Relaxed) as f64,
            move || monotonic.load(Ordering::Relaxed) as f64,
        )
    }
}

fn default_epoch_ms() -> JsNumber {
    JsNumber::new(host_epoch_ms())
}

/// `Date.now()`, for a caller that wants the original's behaviour without a [`Clock`].
#[must_use]
pub fn now() -> JsNumber {
    default_epoch_ms()
}

fn host_epoch_ms() -> f64 {
    // `Date.now()` is an integer count of milliseconds since the epoch, never a fraction:
    // `uuidv7()` validates its timestamp with `Number.isInteger`, so a fractional reading here would
    // make every host-generated id fail.
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    since_epoch.as_millis() as f64
}

fn host_monotonic_ms() -> f64 {
    // `Instant` has no epoch, so this anchors on the process start; the value is only ever
    // subtracted from another reading of the same clock.
    use std::sync::OnceLock;
    use std::time::Instant;
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fixed_clock_reads_its_pin_and_moves() {
        let fixed = FixedClock::new(1_700_000_000_000.4);
        let clock = fixed.clock();
        assert_eq!(clock.now_ms(), 1_700_000_000_000.0);
        fixed.set(1_700_000_001_000.0);
        assert_eq!(clock.now_ms(), 1_700_000_001_000.0);
        // The monotonic reading follows the same pin.
        assert_eq!(clock.monotonic_ms(), 1_700_000_001_000.0);
    }

    #[test]
    fn the_host_clock_moves_forward_and_has_a_real_epoch() {
        let clock = Clock::host();
        let first = clock.monotonic_ms();
        let second = clock.monotonic_ms();
        assert!(second >= first);
        assert!(clock.now_ms() > 1_600_000_000_000.0);
    }
}
