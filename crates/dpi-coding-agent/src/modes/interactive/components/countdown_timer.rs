// A countdown a dialog shows while it waits.
//
// Ported from `countdown-timer.ts`. The original drives this with `setInterval`; Rust has no ambient
// timer and this crate starts no runtime of its own, so `tick` is one second and the host calls it. That
// keeps the arithmetic identical and leaves the clock to whoever owns one.

/// A countdown a dialog shows while it waits.
///
/// The original drives this with `setInterval`; Rust has no ambient timer and this crate starts no
/// runtime of its own, so [`Countdown::tick`] is one second and the host calls it. That keeps the
/// arithmetic - ceiling the seconds, expiring at zero, reporting each step - identical, and leaves the
/// clock to whoever owns one.
pub struct Countdown {
    remaining_seconds: u64,
    expired: bool,
}

impl Countdown {
    /// A countdown of `timeout_ms`, in whole seconds counted up.
    #[must_use]
    pub fn new(timeout_ms: u64) -> Self {
        Self {
            // `Math.ceil(timeoutMs / 1000)`: a 1ms timeout shows `1`, not `0`.
            remaining_seconds: timeout_ms.div_ceil(1000),
            expired: false,
        }
    }

    /// The seconds left.
    #[must_use]
    pub fn remaining(&self) -> u64 {
        self.remaining_seconds
    }

    /// Whether it has run out, which the caller reports once.
    #[must_use]
    pub fn is_expired(&self) -> bool {
        self.expired
    }

    /// Advances one second and answers the new remaining count.
    ///
    /// At zero it reports expiry once and stays expired: a caller that keeps ticking a finished
    /// countdown must not see it fire twice.
    pub fn tick(&mut self) -> u64 {
        if self.expired {
            return 0;
        }
        self.remaining_seconds = self.remaining_seconds.saturating_sub(1);
        if self.remaining_seconds == 0 {
            self.expired = true;
        }
        self.remaining_seconds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_countdown_ceilings_its_first_second() {
        // 1 ms shows as one second, not zero, which is what `Math.ceil` does.
        assert_eq!(Countdown::new(1).remaining(), 1);
        assert_eq!(Countdown::new(1000).remaining(), 1);
        assert_eq!(Countdown::new(1001).remaining(), 2);
    }

    #[test]
    fn a_countdown_expires_once() {
        let mut countdown = Countdown::new(2000);
        assert_eq!(countdown.tick(), 1);
        assert!(!countdown.is_expired());
        assert_eq!(countdown.tick(), 0);
        assert!(countdown.is_expired());
        // Ticking again does not re-fire.
        assert_eq!(countdown.tick(), 0);
        assert!(countdown.is_expired());
    }
}
