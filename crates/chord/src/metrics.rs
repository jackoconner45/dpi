// Chord's cost counters: the work a decision did not ask for, counted through the caller's context.
//
// Design §30: "Chord reports full-value walks, deep copies, encodes, schema validations and
// materializations as ordinary telemetry metrics, always on (no test mode; with the NOOP adapter they
// cost an empty call where such work happens). Tests use the in-memory adapter and assert them per
// hop."
//
// The instruments are made once per (adapter's metrics object, name), which the original does with a
// `WeakMap` keyed by the metrics object. [`instrument`] is that cache: an adapter's metrics object is
// shared through an `Rc`, and [`MetricsCache`] holds it weakly, so a cache entry dies with the
// adapter, and no strong reference keeps an adapter alive (see `crate::cache`).
//
// The names this foundation counts:
//
// | Name | Counted when |
// | --- | --- |
// | `chord.data.walks` | a value tree is walked: a canonical text, a `sameJson` read, an error's explanation |
// | `chord.data.validations` | one compiled schema check runs |
// | `chord.data.compilations` | a Chord-owned schema compiles for the first time |
//
// Under the no-op context (`Context::untraced`) a count is one boolean test: nothing is asked of the
// metrics object, no instrument is looked up and no attribute object is built.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use dpi_telemetry::{InstrumentOptions, SpanAttributes, TelemetryCounter, TelemetryMetrics};

use crate::context::Context;

/// Counts one walk of a value tree: `chord.data.walks`.
pub fn count_walk(context: &Context, amount: u64) {
    add(context, "chord.data.walks", amount as f64);
}

/// Counts one schema check: `chord.data.validations`.
pub fn count_validation(context: &Context) {
    add(context, "chord.data.validations", 1.0);
}

/// Counts one first compile of a Chord-owned schema: `chord.data.compilations`.
pub fn count_compilation(context: &Context) {
    add(context, "chord.data.compilations", 1.0);
}

/// Adds `amount` to `name` on the context's adapter; a no-op context does nothing.
fn add(context: &Context, name: &'static str, amount: f64) {
    if context.untraced() {
        return;
    }
    let metrics = context.metrics();
    instrument(&metrics, name).add(amount, SpanAttributes::new());
}

thread_local! {
    /// The instruments of every live metrics object.
    static CACHE: MetricsCache = const { MetricsCache::new() };
}

fn instrument(metrics: &Rc<dyn TelemetryMetrics>, name: &'static str) -> Rc<dyn TelemetryCounter> {
    CACHE.with(|cache| cache.instrument(metrics, name))
}

/// The instruments of the live metrics objects, one entry per adapter.
///
/// The lookup is a scan, not a map: a process runs one adapter per host, so the list is one to a few
/// entries, and a scan compares pointers instead of hashing a fat pointer's address. The original's
/// `WeakMap` keyed by the metrics object is the same set of entries.
struct MetricsCache {
    entries: RefCell<Vec<Entry>>,
}

struct Entry {
    metrics: Weak<dyn TelemetryMetrics>,
    instruments: RefCell<Vec<(&'static str, Rc<dyn TelemetryCounter>)>>,
}

impl MetricsCache {
    const fn new() -> MetricsCache {
        MetricsCache {
            entries: RefCell::new(Vec::new()),
        }
    }

    fn instrument(
        &self,
        metrics: &Rc<dyn TelemetryMetrics>,
        name: &'static str,
    ) -> Rc<dyn TelemetryCounter> {
        let mut entries = self.entries.borrow_mut();
        let index = entries.iter().position(|entry| {
            entry
                .metrics
                .upgrade()
                .is_some_and(|live| Rc::ptr_eq(&live, metrics))
        });
        let index = match index {
            Some(index) => index,
            None => {
                entries.retain(|entry| entry.metrics.strong_count() > 0);
                entries.push(Entry {
                    metrics: Rc::downgrade(metrics),
                    instruments: RefCell::new(Vec::new()),
                });
                entries.len() - 1
            }
        };
        let entry = &entries[index];
        if let Some((_, instrument)) = entry
            .instruments
            .borrow()
            .iter()
            .find(|(candidate, _)| *candidate == name)
        {
            return Rc::clone(instrument);
        }
        let made = metrics.counter(name, InstrumentOptions::default());
        entry
            .instruments
            .borrow_mut()
            .push((name, Rc::clone(&made)));
        made
    }

    /// Drops the entries of collected adapters, and returns how many remain: the eviction tests' view.
    fn prune(&self) -> usize {
        let mut entries = self.entries.borrow_mut();
        entries.retain(|entry| entry.metrics.strong_count() > 0);
        entries.len()
    }
}

/// How many adapter entries the instrument cache holds, collected adapters included.
///
/// Nothing in the library calls it: an entry of a collected adapter is dropped the next time an adapter lands
/// in the cache, and this is what the eviction tests assert against.
pub fn instrument_entries() -> usize {
    CACHE.with(|cache| cache.entries.borrow().len())
}

/// Drops the entries of collected adapters and returns how many remain.
pub fn prune_instruments() -> usize {
    CACHE.with(MetricsCache::prune)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_telemetry::InMemoryTelemetryContext;

    #[test]
    fn a_counted_walk_reaches_the_adapter() {
        let adapter = InMemoryTelemetryContext::new();
        let span = adapter.span(dpi_telemetry::SpanOptions::new("test"), |span| span.clone());
        let context = crate::context::with_telemetry(span, &crate::context::background_context());
        count_walk(&context, 3);
        let recorded = adapter.get_metrics();
        let walk = recorded
            .iter()
            .find(|metric| metric.name == "chord.data.walks")
            .expect("the walk was recorded");
        assert_eq!(walk.value, 3.0);
    }

    #[test]
    fn a_noop_context_counts_nothing_and_asks_nothing() {
        // A count under the background context must not panic, build an attribute, or make an
        // instrument: it returns before touching the metrics object.
        count_walk(&crate::context::background_context(), 1);
        count_compilation(&crate::context::background_context());
        count_validation(&crate::context::background_context());
    }

    #[test]
    fn instruments_are_made_once_per_adapter() {
        let adapter = InMemoryTelemetryContext::new();
        let metrics = adapter.metrics_capability();
        let first = instrument(&metrics, "chord.data.walks");
        let second = instrument(&metrics, "chord.data.walks");
        assert!(Rc::ptr_eq(&first, &second));
    }

    #[test]
    fn counting_again_makes_no_second_instrument_or_entry() {
        let adapter = InMemoryTelemetryContext::new();
        let context = crate::context::with_telemetry(
            adapter.span(dpi_telemetry::SpanOptions::new("test"), |span| span.clone()),
            &crate::context::background_context(),
        );
        let before = instrument_entries();
        for _ in 0..10 {
            count_walk(&context, 1);
        }
        // One entry for the adapter, one instrument for each name, however many counts.
        assert_eq!(instrument_entries(), before + 1);
        let recorded = adapter.get_metrics();
        assert_eq!(recorded.len(), 10);
        assert!(
            recorded
                .iter()
                .all(|metric| metric.name == "chord.data.walks")
        );
        // A collected adapter's entry goes on the next prune, which is what a `WeakMap` does by itself.
        assert_eq!(prune_instruments(), 1);
    }
}
