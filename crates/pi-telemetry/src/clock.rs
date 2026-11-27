// The clock span times are stamped with: a monotonic high-resolution clock anchored to the wall
// clock, kept in order to the microsecond while the two agree.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::js;

/// How far the anchored clock may part from the wall clock before it is anchored anew.
///
/// More than `Date.now()`'s own truncation to whole milliseconds, less than any step worth
/// following (a wall clock set, or a sleep the monotonic clock did not count).
const TOLERANCE_MS: f64 = 10.0;

/// The two clocks and the epoch offset the original reads from the platform.
///
/// The original calls `performance.now()`, `Date.now()` and `performance.timeOrigin` directly; this
/// crate takes them as a parameter instead, so a caller drives the clock and no test has to replace
/// a global. [`SystemClock`] is the platform reading.
pub trait ClockSource {
    /// `Date.now()`: wall-clock milliseconds since the epoch, whole milliseconds.
    fn wall_ms(&self) -> f64;
    /// `performance.now()`: monotonic milliseconds since the clock's origin.
    fn monotonic_ms(&self) -> f64;
    /// `performance.timeOrigin`: the wall-clock time of the monotonic clock's zero.
    fn origin_ms(&self) -> f64;
}

/// The host's clocks: wall time from the system clock, monotonic time from [`Instant`].
///
/// `origin_ms` is the wall time of the adapter's construction, so `origin_ms + monotonic_ms`
/// reconstructs the wall time of a reading. That is `performance.timeOrigin`'s meaning, and the
/// anchor below corrects it the first time the two disagree by more than [`TOLERANCE_MS`].
pub struct SystemClock {
    baseline: Instant,
    origin_ms: f64,
}

impl SystemClock {
    /// Reads the system clock as the origin.
    pub fn new() -> SystemClock {
        let baseline = Instant::now();
        SystemClock {
            baseline,
            origin_ms: wall_clock_ms(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> SystemClock {
        SystemClock::new()
    }
}

impl ClockSource for SystemClock {
    fn wall_ms(&self) -> f64 {
        wall_clock_ms()
    }

    fn monotonic_ms(&self) -> f64 {
        self.baseline.elapsed().as_secs_f64() * 1000.0
    }

    fn origin_ms(&self) -> f64 {
        self.origin_ms
    }
}

fn wall_clock_ms() -> f64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_millis() as f64,
        // Before 1970: the original's `Date.now()` is negative there too.
        Err(error) => -(error.duration().as_millis() as f64),
    }
}

/// `ms` rounded to the microsecond, as span times are recorded and printed.
pub fn microseconds(ms: f64) -> f64 {
    js::round(ms * 1000.0) / 1000.0
}

/// `performance.now()` plus an anchor to the wall clock, re-anchored when the two drift apart.
///
/// While the two agree within [`TOLERANCE_MS`], times in one process keep their order and spacing to
/// the microsecond; past that the clock follows the wall clock again, at whole milliseconds. One
/// instance is shared by every adapter that should agree on times, which is why it owns the anchor
/// rather than reading it from a module: the original's anchor is a module-level `let`.
pub struct AnchoredClock {
    source: Rc<dyn ClockSource>,
    anchor: Cell<f64>,
}

impl AnchoredClock {
    /// Builds a clock anchored at its source's origin, which is `performance.timeOrigin`.
    pub fn new(source: Rc<dyn ClockSource>) -> AnchoredClock {
        let anchor = source.origin_ms();
        AnchoredClock {
            source,
            anchor: Cell::new(anchor),
        }
    }

    /// The source reading behind this clock, so an adapter can also read the raw wall clock for
    /// measurement intervals.
    pub fn source(&self) -> &Rc<dyn ClockSource> {
        &self.source
    }

    /// Now as milliseconds since the epoch, rounded to the microsecond.
    pub fn telemetry_now(&self) -> f64 {
        let monotonic = self.source.monotonic_ms();
        let wall = self.source.wall_ms();
        let anchored = self.anchor.get();
        if (anchored + monotonic - wall).abs() > TOLERANCE_MS {
            self.anchor.set(wall - monotonic);
        }
        microseconds(self.anchor.get() + monotonic)
    }

    /// The raw wall clock, which measurement intervals are bucketed by.
    pub fn wall_now(&self) -> f64 {
        self.source.wall_ms()
    }
}

thread_local! {
    // The process-wide clock: the original's module-level anchor, so every adapter created without
    // its own clock stamps times that agree.
    static DEFAULT_CLOCK: Rc<AnchoredClock> =
        Rc::new(AnchoredClock::new(Rc::new(SystemClock::new())));
}

/// The shared anchored clock, for adapters that take the default.
pub fn default_clock() -> Rc<AnchoredClock> {
    DEFAULT_CLOCK.with(Rc::clone)
}

/// Now as milliseconds since the epoch, rounded to the microsecond, from the shared clock.
pub fn telemetry_now() -> f64 {
    default_clock().telemetry_now()
}

/// A clock a test controls: the two readings and the origin, set by the caller.
///
/// The oracle fixtures pin every timestamp, so the port needs the same two numbers; keeping them
/// injectable is also what lets a host substitute a fake clock without touching this crate.
#[derive(Clone, Debug, Default)]
pub struct FixedClock {
    inner: std::cell::RefCell<FixedClockReading>,
}

/// One reading of a [`FixedClock`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FixedClockReading {
    /// `Date.now()`.
    pub wall_ms: f64,
    /// `performance.now()`.
    pub monotonic_ms: f64,
    /// `performance.timeOrigin`.
    pub origin_ms: f64,
}

impl FixedClock {
    /// A clock at one reading.
    pub fn new(reading: FixedClockReading) -> FixedClock {
        FixedClock {
            inner: std::cell::RefCell::new(reading),
        }
    }

    /// Replaces the reading, as a caller advancing a fake clock does.
    pub fn set(&self, reading: FixedClockReading) {
        *self.inner.borrow_mut() = reading;
    }

    /// The current reading, for a caller that has to restore it.
    pub fn reading(&self) -> FixedClockReading {
        *self.inner.borrow()
    }
}

impl ClockSource for FixedClock {
    fn wall_ms(&self) -> f64 {
        self.inner.borrow().wall_ms
    }

    fn monotonic_ms(&self) -> f64 {
        self.inner.borrow().monotonic_ms
    }

    fn origin_ms(&self) -> f64 {
        self.inner.borrow().origin_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_anchor_follows_the_wall_clock_past_the_tolerance() {
        let clock = Rc::new(FixedClock::new(FixedClockReading {
            wall_ms: 80_000.0,
            monotonic_ms: 1000.0,
            origin_ms: 79_000.0,
        }));
        let anchored = AnchoredClock::new(clock);
        // 79_000 + 1000 = 80_000, which is the wall clock: no re-anchor.
        assert_eq!(anchored.telemetry_now(), 80_000.0);
    }

    #[test]
    fn times_keep_their_microsecond_spacing_within_the_tolerance() {
        let clock = Rc::new(FixedClock::new(FixedClockReading {
            wall_ms: 50_000.0,
            monotonic_ms: 1000.25,
            origin_ms: 49_000.0,
        }));
        let anchored = AnchoredClock::new(clock.clone());
        assert_eq!(anchored.telemetry_now(), 50_000.25);
        clock.set(FixedClockReading {
            wall_ms: 50_000.0,
            monotonic_ms: 1000.7512,
            origin_ms: 49_000.0,
        });
        assert_eq!(anchored.telemetry_now(), 50_000.751);
    }

    #[test]
    fn a_wall_clock_step_past_the_tolerance_re_anchors() {
        let clock = Rc::new(FixedClock::new(FixedClockReading {
            wall_ms: 80_000.0,
            monotonic_ms: 1000.0,
            origin_ms: 79_000.0,
        }));
        let anchored = AnchoredClock::new(clock.clone());
        assert_eq!(anchored.telemetry_now(), 80_000.0);
        clock.set(FixedClockReading {
            wall_ms: 80_005.0,
            monotonic_ms: 1003.5,
            origin_ms: 79_000.0,
        });
        // Within the tolerance the anchored clock keeps its own spacing.
        assert_eq!(anchored.telemetry_now(), 80_003.5);
        clock.set(FixedClockReading {
            wall_ms: 3_650_004.0,
            monotonic_ms: 1004.0,
            origin_ms: 79_000.0,
        });
        assert_eq!(anchored.telemetry_now(), 3_650_004.0);
        clock.set(FixedClockReading {
            wall_ms: 3_650_004.0,
            monotonic_ms: 1004.125,
            origin_ms: 79_000.0,
        });
        assert_eq!(anchored.telemetry_now(), 3_650_004.125);
    }
}
