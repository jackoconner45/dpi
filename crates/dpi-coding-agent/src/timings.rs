// Startup timing instrumentation, enabled by `DPI_TIMING=1`.
//
// `core/timings.ts` exists to answer "where did startup spend its time". It is a no-op unless the
// variable is set, so nothing in the hot path depends on it: every function returns immediately when
// [`is_enabled`] is false.
//
// ## Why the clock is a parameter
//
// The original reads `Date.now()` directly. This crate's convention is that a clock is the host's, so
// the timing functions take milliseconds since the epoch from the caller. A layer that already
// records a timestamp (the agent loop's [`dpi_agent::Clock`]) passes that; a test passes constants and
// asserts the exact table.
//
// ## Output
//
// The original writes to stderr, because stdout is the terminal's render target. The port renders to a
// string and offers [`print_timings`] to write it to stderr, so a test can compare the text without
// capturing a process's stderr.

use std::collections::BTreeMap;
use std::sync::Mutex;

/// The two timing streams the original keeps apart, because extensions load after the CLI starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum TimingLabel {
    /// Everything before extensions load.
    #[default]
    Main,
    /// Extension loading.
    Extensions,
}

impl TimingLabel {
    /// The label's spelling in the rendered table.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            TimingLabel::Main => "main",
            TimingLabel::Extensions => "extensions",
        }
    }
}

/// One labelled span: the elapsed time since the previous span in the same namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timing {
    /// What the span was called, such as `load config`.
    pub label: String,
    /// Milliseconds since the previous span.
    pub ms: i64,
}

/// A namespace's spans and the timestamp the next span measures from.
#[derive(Clone, Debug, Default)]
struct Namespace {
    timings: Vec<Timing>,
    last_time: i64,
}

/// A timing run: one namespace per label, created on first use.
#[derive(Debug, Default)]
pub struct Timings {
    enabled: bool,
    namespaces: Mutex<BTreeMap<TimingLabel, Namespace>>,
}

impl Timings {
    /// Instrumentation that records, for the host when `DPI_TIMING=1`.
    #[must_use]
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            namespaces: Mutex::new(BTreeMap::new()),
        }
    }

    /// Instrumentation that records nothing, which is the default.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            namespaces: Mutex::new(BTreeMap::new()),
        }
    }

    /// Reads `DPI_TIMING`, which is how the original decides.
    ///
    /// The environment is read here rather than inside each call so a long run's enabled state cannot
    /// change mid-flight.
    #[must_use]
    pub fn from_environment() -> Self {
        match std::env::var("DPI_TIMING") {
            Ok(value) if value == "1" => Self::enabled(),
            _ => Self::disabled(),
        }
    }

    /// Whether spans are recorded at all.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Restarts a namespace at `now`, dropping the spans it had.
    pub fn reset(&self, label: TimingLabel, now_ms: i64) {
        if !self.enabled {
            return;
        }
        self.namespaces.lock().expect("timings lock").insert(
            label,
            Namespace {
                timings: Vec::new(),
                last_time: now_ms,
            },
        );
    }

    /// Records a span from the previous span in `label` up to `now`.
    ///
    /// A namespace that was never reset starts at its first `time` call, giving that first span zero
    /// duration rather than the age of the process, which is what the original's lazily created
    /// namespace does.
    pub fn time(&self, label_text: impl Into<String>, label: TimingLabel, now_ms: i64) {
        if !self.enabled {
            return;
        }
        let mut guard = self.namespaces.lock().expect("timings lock");
        let namespace = guard.entry(label).or_insert_with(|| Namespace {
            timings: Vec::new(),
            last_time: now_ms,
        });
        namespace.timings.push(Timing {
            label: label_text.into(),
            ms: now_ms - namespace.last_time,
        });
        namespace.last_time = now_ms;
    }

    /// The spans recorded for one namespace, in order.
    #[must_use]
    pub fn spans(&self, label: TimingLabel) -> Vec<Timing> {
        self.namespaces
            .lock()
            .expect("timings lock")
            .get(&label)
            .map(|n| n.timings.clone())
            .unwrap_or_default()
    }

    /// The rendered table, or `None` when instrumentation is off or nothing was recorded.
    ///
    /// A namespace with no spans is skipped, matching the original. Spans recorded with a negative
    /// duration are dropped: they mean the clock went backwards, which a wall clock can do and a
    /// monotonic one cannot.
    #[must_use]
    pub fn render(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let guard = self.namespaces.lock().expect("timings lock");
        let mut out = String::new();
        for (label, namespace) in guard.iter() {
            let printable: Vec<&Timing> = namespace.timings.iter().filter(|t| t.ms >= 0).collect();
            if printable.is_empty() {
                continue;
            }
            let title = format!("Startup Timings: {}", label.as_str());
            out.push_str(&format!("\n--- {title} ---\n"));
            for timing in &printable {
                out.push_str(&format!("  {}: {}ms\n", timing.label, timing.ms));
            }
            let total: i64 = printable.iter().map(|t| t.ms).sum();
            out.push_str(&format!("  TOTAL: {total}ms\n"));
            out.push_str(&format!("{}\n", "-".repeat(title.len() + 8)));
        }
        if out.is_empty() { None } else { Some(out) }
    }
}
