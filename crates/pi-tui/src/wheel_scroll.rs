// Wheel-event-to-line-count conversion, ported from packages/tui/src/wheel-scroll.ts.
//
// A wheel notch is not a fixed number of lines: on macOS two-finger scrolling the OS already
// accelerated the delta and emits one event per line, while everywhere else one event is one notch
// and a fast spin needs more lines per event to feel the same. `"auto"` mode measures inter-event
// timing for that second case.
//
// Timers: `WheelScrollAccelerator::next` takes the event time as an argument instead of reading
// `performance.now()` itself. This follows `stdin_buffer` and `loader`, which expose deadlines and
// let the host drive the clock: a library that reads an ambient clock cannot be tested at an exact
// 200 ms boundary, and nothing in the port owns an event loop to supply one.
//
// The original's `terminalAcceleratesWheel` reads `process.platform` and `process.env`. A `cfg`
// check alone cannot reproduce it, because the interesting question is what the *client* is and an
// SSH session reports nothing about it, so the values it reads are an injectable
// [`WheelEnvironment`]: `WheelEnvironment::from_process` fills it from this process, and a test can
// fill it with any platform/SSH combination.

/// Logical lines moved per wheel event, or [`WheelScrollLines::Auto`] to accelerate fast spins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WheelScrollLines {
    /// A fixed count.
    ///
    /// The original accepts any number and floors it (`Math.max(1, Math.floor(lines))`), and a
    /// non-finite count falls back to one line. The count is a `u32` here, so the floor happens at
    /// the boundary: a caller who would pass 2.7 passes 2, which is the same count the original
    /// emits, and the lower clamp below covers 0.
    Fixed(u32),
    /// Follow event velocity: an isolated notch moves one line, a fast spin up to
    /// [`MAX_AUTO_LINES`].
    #[default]
    Auto,
}

/// Several events closer than this belong to one physical notch (Ghostty emits them ~4 ms apart) or
/// come from a high-resolution source. They move one line each and do not accelerate.
pub const BURST_GAP_MS: f64 = 5.0;

/// A pause longer than this ends a scroll gesture.
pub const GESTURE_GAP_MS: f64 = 200.0;

/// Average event gap that maps to one line per event. Faster events scale up proportionally.
pub const REFERENCE_GAP_MS: f64 = 100.0;

/// Ceiling on the accelerated line count per event.
pub const MAX_AUTO_LINES: f64 = 6.0;

/// A scroll direction, as the sign of the wheel delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelDirection {
    Up,
    Down,
}

impl WheelDirection {
    /// The sign the original passes around: `-1` for up, `1` for down.
    pub fn sign(self) -> i8 {
        match self {
            WheelDirection::Up => -1,
            WheelDirection::Down => 1,
        }
    }
}

/// The host facts `terminalAcceleratesWheel` reads: the OS and the three SSH variables.
///
/// The original reads `process.platform` and `process.env` directly. Reproducing that as an
/// injectable value keeps the platform/SSH matrix testable on any machine, which a compile-time
/// `cfg` could not do: the question is what the *client* is, and an SSH session reports nothing
/// about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WheelEnvironment {
    /// `process.platform === "darwin"`.
    pub is_macos: bool,
    /// `process.env.SSH_CONNECTION !== undefined`.
    pub ssh_connection: bool,
    /// `process.env.SSH_CLIENT !== undefined`.
    pub ssh_client: bool,
    /// `process.env.SSH_TTY !== undefined`.
    pub ssh_tty: bool,
}

impl WheelEnvironment {
    /// Read the environment of this process, the way the original reads it.
    ///
    /// `is_macos` comes from the build target, which is what `process.platform` reports. The SSH
    /// variables are read at call time; caching them would make the answer depend on when the
    /// accelerator was constructed rather than on the session it runs in.
    pub fn from_process() -> Self {
        let present = |name: &str| std::env::var_os(name).is_some();
        Self {
            is_macos: cfg!(target_os = "macos"),
            ssh_connection: present("SSH_CONNECTION"),
            ssh_client: present("SSH_CLIENT"),
            ssh_tty: present("SSH_TTY"),
        }
    }

    /// Whether the terminal's wheel deltas are already accelerated by the OS and arrive one per
    /// line.
    ///
    /// Local macOS terminals accelerate wheel and trackpad input themselves; other platforms, and
    /// SSH sessions where the client platform is unknown, usually send one event per notch.
    pub fn terminal_accelerates_wheel(&self) -> bool {
        self.is_macos && !self.ssh_connection && !self.ssh_client && !self.ssh_tty
    }
}

/// Converts wheel events into line counts.
///
/// In [`WheelScrollLines::Auto`] mode on terminals that do not accelerate wheel input, the count
/// follows event velocity: an isolated notch moves one line, while a fast spin moves up to
/// [`MAX_AUTO_LINES`] lines per event. Notches 100 ms apart move 1 line each, 50 ms apart move 2, and
/// 20 ms apart move 5.
pub struct WheelScrollAccelerator {
    lines: WheelScrollLines,
    accelerate: bool,
    /// Time of the last event, in milliseconds; `f64::NEG_INFINITY` before the first one.
    last_time: f64,
    last_direction: i8,
    average_gap: Option<f64>,
    /// Fraction of a line left over from the previous event, so a steady 1.5 lines per event
    /// becomes 1, 2, 1, 2 rather than always rounding down.
    carry: f64,
}

impl WheelScrollAccelerator {
    /// An accelerator with explicit settings.
    pub fn new(lines: WheelScrollLines, accelerate: bool) -> Self {
        Self {
            lines,
            accelerate,
            last_time: f64::NEG_INFINITY,
            last_direction: 0,
            average_gap: None,
            carry: 0.0,
        }
    }

    /// An accelerator that detects wheel acceleration from this process's environment.
    ///
    /// This is the original's default constructor argument `accelerate = !terminalAcceleratesWheel()`.
    pub fn with_environment(lines: WheelScrollLines, environment: WheelEnvironment) -> Self {
        Self::new(lines, !environment.terminal_accelerates_wheel())
    }

    /// An accelerator for the default `"auto"` line count, detecting wheel acceleration from this
    /// process's environment.
    pub fn from_process() -> Self {
        Self::with_environment(WheelScrollLines::Auto, WheelEnvironment::from_process())
    }

    /// The configured line count.
    pub fn lines(&self) -> WheelScrollLines {
        self.lines
    }

    /// Change the line count and forget the current gesture.
    pub fn set_lines(&mut self, lines: WheelScrollLines) {
        self.lines = lines;
        self.reset();
    }

    /// Whether auto mode accelerates on this terminal.
    pub fn accelerates(&self) -> bool {
        self.accelerate
    }

    /// The positive line count for a wheel event in `direction` at time `now_ms`.
    ///
    /// `now_ms` is the host's monotonic clock in milliseconds, as `performance.now()` is the
    /// original's. Only differences matter, so the epoch is the caller's business.
    pub fn next(&mut self, direction: WheelDirection, now_ms: f64) -> usize {
        match self.lines {
            // `Math.max(1, Math.floor(lines))`; the count is already an integer here, so only the
            // lower clamp applies.
            WheelScrollLines::Fixed(lines) => return lines.max(1) as usize,
            WheelScrollLines::Auto => {
                if !self.accelerate {
                    return 1;
                }
            }
        }

        let gap = now_ms - self.last_time;
        let same_gesture = direction.sign() == self.last_direction && gap <= GESTURE_GAP_MS;
        self.last_time = now_ms;
        self.last_direction = direction.sign();
        if !same_gesture {
            self.average_gap = None;
            self.carry = 0.0;
            return 1;
        }
        if gap < BURST_GAP_MS {
            return 1;
        }

        // `Math.min` then `Math.max` is the original's order, so a slow gesture still moves one line.
        self.average_gap = match self.average_gap {
            None => Some(gap),
            Some(average) => Some((average + gap) / 2.0),
        };
        let average_gap = self.average_gap.unwrap_or(gap);
        let lines = MAX_AUTO_LINES.min(REFERENCE_GAP_MS / average_gap).max(1.0) + self.carry;
        let whole = lines.floor();
        self.carry = lines - whole;
        // The clamp above makes `whole` at least one line whenever the carry is non-negative.
        whole as usize
    }

    /// Forget the current gesture, as an interruption (a key, a resize) should.
    fn reset(&mut self) {
        self.last_time = f64::NEG_INFINITY;
        self.last_direction = 0;
        self.average_gap = None;
        self.carry = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accelerator() -> WheelScrollAccelerator {
        WheelScrollAccelerator::new(WheelScrollLines::Auto, true)
    }

    #[test]
    fn a_fixed_count_is_at_least_one_line() {
        // `Math.max(1, Math.floor(lines))`: zero becomes one line.
        let mut accelerator = WheelScrollAccelerator::new(WheelScrollLines::Fixed(0), true);
        assert_eq!(accelerator.next(WheelDirection::Down, 0.0), 1);
        assert_eq!(
            WheelScrollAccelerator::new(WheelScrollLines::Fixed(3), true)
                .next(WheelDirection::Down, 0.0),
            3
        );
        accelerator.set_lines(WheelScrollLines::Fixed(3));
        assert_eq!(accelerator.next(WheelDirection::Down, 1000.0), 3);
    }

    #[test]
    fn a_terminal_that_accelerates_always_moves_one_line() {
        let environment = WheelEnvironment {
            is_macos: true,
            ..WheelEnvironment::default()
        };
        let mut accelerator =
            WheelScrollAccelerator::with_environment(WheelScrollLines::Auto, environment);
        assert!(!accelerator.accelerates());
        for step in 0..10 {
            assert_eq!(
                accelerator.next(WheelDirection::Down, f64::from(step) * 20.0),
                1
            );
        }
    }

    #[test]
    fn the_first_event_of_a_gesture_moves_one_line() {
        assert_eq!(accelerator().next(WheelDirection::Down, 0.0), 1);
    }

    #[test]
    fn a_direction_change_starts_a_new_gesture() {
        let mut accelerator = accelerator();
        assert_eq!(accelerator.next(WheelDirection::Down, 0.0), 1);
        // A reversal is a new gesture even when it arrives 20 ms later, so the fast-spin average
        // must not carry over.
        assert_eq!(accelerator.next(WheelDirection::Up, 20.0), 1);
        assert_eq!(accelerator.next(WheelDirection::Up, 21.0), 1);
    }

    #[test]
    fn the_gesture_boundary_is_inclusive_at_two_hundred_milliseconds() {
        let mut accelerator = accelerator();
        accelerator.next(WheelDirection::Down, 0.0);
        // Exactly GESTURE_GAP_MS still belongs to the gesture; one more millisecond does not. A
        // 200 ms gap is not accelerated yet because nothing was measured before it.
        assert_eq!(accelerator.next(WheelDirection::Down, GESTURE_GAP_MS), 1);
        let mut later = WheelScrollAccelerator::new(WheelScrollLines::Auto, true);
        later.next(WheelDirection::Down, 0.0);
        assert_eq!(later.next(WheelDirection::Down, 201.0), 1);
    }

    #[test]
    fn burst_events_move_one_line_each() {
        let mut accelerator = accelerator();
        accelerator.next(WheelDirection::Down, 0.0);
        // Ghostty emits the events of one physical notch ~4 ms apart.
        for step in 1..=4 {
            assert_eq!(
                accelerator.next(WheelDirection::Down, f64::from(step) * 4.0),
                1
            );
        }
    }

    #[test]
    fn the_reference_gap_moves_one_line_per_event() {
        let mut accelerator = accelerator();
        accelerator.next(WheelDirection::Down, 0.0);
        assert_eq!(accelerator.next(WheelDirection::Down, REFERENCE_GAP_MS), 1);
    }

    /// Feed gaps (in milliseconds) after the first event and collect every line count.
    ///
    /// The gaps are the expectations, so a reader can see the velocity curve the way the original's
    /// documentation describes it. Every sequence below was read off the original.
    fn counts_for(gaps: &[f64]) -> Vec<usize> {
        let mut accelerator = accelerator();
        let mut now = 0.0;
        let mut counts = vec![accelerator.next(WheelDirection::Down, now)];
        for gap in gaps {
            now += gap;
            counts.push(accelerator.next(WheelDirection::Down, now));
        }
        counts
    }

    #[test]
    fn faster_events_accelerate_proportionally() {
        // 100 ms apart is one line per event, 50 ms apart is two, 20 ms apart is five.
        assert_eq!(counts_for(&[100.0, 100.0, 100.0]), vec![1, 1, 1, 1]);
        assert_eq!(counts_for(&[50.0; 4]), vec![1, 2, 2, 2, 2]);
        let twenty = counts_for(&[20.0; 11]);
        assert_eq!(&twenty[1..], &[5; 11]);
    }

    #[test]
    fn a_burst_larger_than_the_floor_still_moves_one_line() {
        // The gap has to exceed the burst floor to count as velocity at all, so a 4 ms stream stays
        // at one line per event no matter how many events arrive; a 5 ms stream accelerates fully.
        assert_eq!(counts_for(&[4.0; 4]), vec![1, 1, 1, 1, 1]);
        assert_eq!(counts_for(&[5.0; 3]), vec![1, 6, 6, 6]);
        assert_eq!(counts_for(&[1.0; 3]), vec![1, 1, 1, 1]);
    }

    #[test]
    fn the_cap_is_six_lines_per_event() {
        // 100/5 = 20 lines per event would be scaled by the ratio; the cap holds it at six.
        assert_eq!(counts_for(&[5.0; 3]), vec![1, 6, 6, 6]);
    }

    #[test]
    fn the_carry_folds_a_fractional_rate_into_whole_counts() {
        // The average smooths toward the real rate, so a settling 80 ms stream reads
        // 1, 1, 1, 2, 1, 1, 1, 2 ... and every count stays a whole line.
        assert_eq!(
            counts_for(&[100.0, 80.0, 80.0, 80.0, 80.0, 80.0, 80.0, 80.0]),
            vec![1, 1, 1, 1, 1, 1, 1, 2, 1]
        );
    }

    #[test]
    fn a_long_pause_resets_the_average_and_the_carry() {
        let mut accelerator = accelerator();
        accelerator.next(WheelDirection::Down, 0.0);
        accelerator.next(WheelDirection::Down, 20.0);
        accelerator.next(WheelDirection::Down, 40.0);
        // Past the gesture gap: the next event starts over, so the fast-spin average is gone.
        assert_eq!(accelerator.next(WheelDirection::Down, 1000.0), 1);
        assert_eq!(accelerator.next(WheelDirection::Down, 1100.0), 1);
    }

    #[test]
    fn the_platform_check_covers_every_macos_and_ssh_combination() {
        let cases = [
            (true, false, false, false, true),
            (true, true, false, false, false),
            (true, false, true, false, false),
            (true, false, false, true, false),
            (false, false, false, false, false),
            (false, true, true, true, false),
        ];
        for (is_macos, ssh_connection, ssh_client, ssh_tty, expected) in cases {
            let environment = WheelEnvironment {
                is_macos,
                ssh_connection,
                ssh_client,
                ssh_tty,
            };
            assert_eq!(
                environment.terminal_accelerates_wheel(),
                expected,
                "{environment:?}"
            );
            assert_eq!(
                WheelScrollAccelerator::with_environment(WheelScrollLines::Auto, environment)
                    .accelerates(),
                !expected,
                "{environment:?}"
            );
        }
    }

    #[test]
    fn an_unknown_gesture_is_reset_by_set_lines() {
        let mut accelerator = accelerator();
        accelerator.next(WheelDirection::Down, 0.0);
        accelerator.next(WheelDirection::Down, 20.0);
        accelerator.next(WheelDirection::Down, 40.0);
        accelerator.set_lines(WheelScrollLines::Auto);
        // The gesture was forgotten, so this is a first event again.
        assert_eq!(accelerator.next(WheelDirection::Down, 60.0), 1);
    }
}
