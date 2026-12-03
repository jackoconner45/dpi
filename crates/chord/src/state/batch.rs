// The batch: one commit's adoptions, then one frame per changed source, then the flushes it collected,
// then whatever the flushes deferred, as the next commit.
//
// The original is `src/state/batch.ts`, one per host, and this is its whole shape:
//
// * a commit's adoptions run first, then every source the commit listed delivers its frame, still
//   synchronously, so a listener sees the commit's whole effect in one call (`design.md` §11, W1);
// * a pure compute (`compute`) refuses every change made inside it: a derive is computed from its
//   sources, and changing one meanwhile would read half a revision;
// * the diffs a commit's frames made are cached by the two values they were made from, so two sources
//   handed the same two values (a shared read's subscribers) diff them once. The cache is cleared when
//   the commit ends, so it never keeps a later value alive through an earlier one;
// * a change made while the flushes send lands in the next commit, so one commit stays one message per
//   link and origin;
// * `soon` is the original's microtask for changes that arrive outside any commit. This port has no
//   event loop (`watch.rs` states the rule), so `soon` queues and the owner calls
//   [`Batch::flush_soon`]: that call is the microtask.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dpi_schema::Value as JsonValue;
use dpi_telemetry::{InstrumentOptions, SpanAttributes, TelemetryCounter, TelemetryMetrics};

use crate::context::Context;
use crate::data::{ChordError, InvalidReason};
use crate::delta::Op;
use crate::documents::error::DocumentError;

/// What a batch reports to its host: a watch listener that threw, or a frame delivery that failed.
#[derive(Clone, Debug, PartialEq)]
pub enum BatchError {
    /// A watch listener threw; that watch ends `listener_error`.
    ListenerError(Rc<str>),
    /// A source could not deliver its frame; the others still deliver.
    DeliveryFailed(Rc<str>),
}

impl BatchError {
    /// The error as the original's tagged value spells it.
    pub fn kind(&self) -> &'static str {
        match self {
            BatchError::ListenerError(_) => "listener_error",
            BatchError::DeliveryFailed(_) => "delivery_failed",
        }
    }

    /// The error's message.
    pub fn message(&self) -> &str {
        match self {
            BatchError::ListenerError(message) | BatchError::DeliveryFailed(message) => message,
        }
    }
}

/// What a commit lists to get its frame delivered: a watched source it changed, JSON or (in a later
/// slice) native. The original's `Delivered`.
pub trait Delivered {
    /// Delivers this batch's frame to the source's watches and subscribers; called once per batch that
    /// listed it.
    fn deliver(&self, context: &Context);
}

/// The diffs a commit's frames made: one entry per (value before, value after) pair.
///
/// A `Vec` scanned by identity, not a map: a commit makes one entry per watched framed source, and a
/// `JsonValue` has no identity hash (the original's `Map` is keyed by `===`, which is what
/// [`same_identity`] decides).
#[derive(Default)]
struct Diffs {
    entries: Vec<(JsonValue, JsonValue, Rc<Vec<Op>>)>,
}

impl Diffs {
    fn get(&self, before: &JsonValue, after: &JsonValue) -> Option<Rc<Vec<Op>>> {
        self.entries
            .iter()
            .find(|(candidate, made_after, _)| {
                same_identity(candidate, before) && same_identity(made_after, after)
            })
            .map(|(_, _, ops)| Rc::clone(ops))
    }

    fn set(&mut self, before: JsonValue, after: JsonValue, ops: Rc<Vec<Op>>) {
        self.entries.push((before, after, ops));
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

/// One commit: the sources it listed, the flushes it collected and the diffs its frames made.
#[derive(Default)]
struct Commit {
    changed: Vec<Rc<dyn Delivered>>,
    flushes: Vec<Box<dyn FnMut(&Context)>>,
    diffs: Diffs,
    /// Set while the commit's flushes run: a change made now lands in the next commit.
    sending: bool,
}

impl Commit {
    fn reset(&mut self) {
        self.changed.clear();
        self.flushes.clear();
        self.diffs.clear();
        self.sending = false;
    }
}

/// A host's batch: the reentrancy flags, the watched sources a commit changed, and where background
/// errors go.
pub struct Batch {
    running: Cell<bool>,
    computing: Cell<bool>,
    commit: RefCell<Commit>,
    /// Changes `within` deferred while the flushes sent, for the next commit.
    later: RefCell<Vec<Box<dyn FnOnce(&Context)>>>,
    /// Changes `soon` collected for the commit on the next microtask, while one is queued.
    soon: RefCell<Option<Vec<Box<dyn FnOnce(&Context)>>>>,
    /// Where a report goes: the host's `onError`.
    report: RefCell<Option<Box<dyn FnMut(BatchError)>>>,
    /// The host's telemetry adapter: the derive and registry counters go to its metrics.
    metrics: RefCell<Option<Rc<dyn TelemetryMetrics>>>,
    /// The instruments this batch already made on that adapter, one per name.
    counters: RefCell<Vec<(&'static str, Rc<dyn TelemetryCounter>)>>,
    /// How many sources the current commit delivered, for a test that pins "one frame per batch".
    delivered: Cell<usize>,
    /// How many sources the last commit delivered: the list itself is cleared when the commit ends,
    /// and a test that pins "one delivery per batch" asks after it.
    last_delivered: Cell<usize>,
    /// Which commit is running. A framed source reports one failure per commit, so it asks this to
    /// tell "another failure in this commit" from "a new episode" (`framed.rs`).
    commit_serial: Cell<u64>,
}

impl Default for Batch {
    fn default() -> Batch {
        Batch::new()
    }
}

impl Batch {
    /// An idle batch that reports to nobody and counts nothing.
    pub fn new() -> Batch {
        Batch {
            running: Cell::new(false),
            computing: Cell::new(false),
            commit: RefCell::new(Commit::default()),
            later: RefCell::new(Vec::new()),
            soon: RefCell::new(None),
            report: RefCell::new(None),
            metrics: RefCell::new(None),
            counters: RefCell::new(Vec::new()),
            delivered: Cell::new(0),
            last_delivered: Cell::new(0),
            commit_serial: Cell::new(0),
        }
    }

    /// An idle batch whose counters go to `metrics` (the host's adapter).
    pub fn with_metrics(metrics: Rc<dyn TelemetryMetrics>) -> Batch {
        let batch = Batch::new();
        *batch.metrics.borrow_mut() = Some(metrics);
        batch
    }

    /// Reports background errors to `report` (the host's `onError`).
    pub fn set_report(&self, report: impl FnMut(BatchError) + 'static) {
        *self.report.borrow_mut() = Some(Box::new(report));
    }

    /// Reports a throwing watch listener's error where the host's `onError` goes; what a watch gets as
    /// its `report`.
    pub fn report_listener(&self, error: Rc<str>) {
        self.report(BatchError::ListenerError(error));
    }

    /// Reports a background error, when anyone listens.
    pub fn report(&self, error: BatchError) {
        let mut slot = self.report.borrow_mut();
        if let Some(report) = slot.as_mut() {
            report(error);
        }
    }

    /// Whether a commit's adoption, a delivery or a derive compute runs now: a change made now lands in
    /// this batch.
    pub fn running(&self) -> bool {
        self.running.get()
    }

    /// Whether a pure compute runs now (a derive's, a registry's `compose`).
    pub fn computing(&self) -> bool {
        self.computing.get()
    }

    /// Throws `invalid/reentrant` inside the batch: `operation` may not run during adoptions or derive
    /// computes.
    pub fn assert_outside(&self, operation: &str) -> Result<(), DocumentError> {
        if !self.running.get() {
            return Ok(());
        }
        Err(DocumentError::from(ChordError::invalid(
            InvalidReason::Reentrant,
            format!("{operation} inside a commit or a derive compute"),
            None,
        )))
    }

    /// Throws `invalid/reentrant` inside a pure compute: `operation` would change a source while one is
    /// computed from it. A change inside an adoption is fine (it lands in its own batch).
    pub fn assert_not_computing(&self, operation: &str) -> Result<(), DocumentError> {
        if !self.computing.get() {
            return Ok(());
        }
        Err(DocumentError::from(ChordError::invalid(
            InvalidReason::Reentrant,
            format!("{operation} inside a derive compute or a compose"),
            None,
        )))
    }

    /// Runs the pure compute `work`, with changes refused inside it; nests.
    pub fn compute<T>(&self, work: impl FnOnce() -> T) -> T {
        let running = self.running.replace(true);
        let computing = self.computing.replace(true);
        let result = work();
        self.running.set(running);
        self.computing.set(computing);
        result
    }

    /// Runs `work` with reentrant calls refused; nests (a derive compute inside a commit).
    pub fn run<T>(&self, work: impl FnOnce() -> T) -> T {
        let outer = self.running.replace(true);
        let result = work();
        self.running.set(outer);
        result
    }

    /// One commit: `adopt` runs first, then one frame for every source it listed, then the flushes those
    /// deliveries listed, then whatever the flushes deferred, as the next commit.
    pub fn commit(&self, context: &Context, adopt: impl FnOnce()) {
        // A commit inside a pure compute is allowed: the compute reads sources, and an adoption that
        // needs one lands in a commit of its own without becoming a write inside the compute.
        let computing = self.computing.replace(false);
        self.run_commit(context, adopt);
        loop {
            let later = std::mem::take(&mut *self.later.borrow_mut());
            if later.is_empty() {
                break;
            }
            self.run_commit(context, || {
                for defer in later {
                    defer(context);
                }
            });
        }
        self.computing.set(computing);
    }

    /// The adoptions, the deliveries and the flushes of one commit, without the deferred changes.
    fn run_commit(&self, context: &Context, adopt: impl FnOnce()) {
        self.commit_serial.set(self.commit_serial.get() + 1);
        let outer = self.running.replace(true);
        self.commit.borrow_mut().sending = false;
        adopt();
        let changed = std::mem::take(&mut self.commit.borrow_mut().changed);
        self.last_delivered.set(changed.len());
        for source in changed {
            self.delivered.set(self.delivered.get() + 1);
            source.deliver(context);
        }
        self.commit.borrow_mut().sending = true;
        let flushes = std::mem::take(&mut self.commit.borrow_mut().flushes);
        for mut flush in flushes {
            flush(context);
        }
        self.commit.borrow_mut().reset();
        self.running.set(outer);
    }

    /// Runs `adopt` inside the commit running now, which delivers what it changed; outside one, as a
    /// commit of its own; while a commit's flushes send, as the next commit (a link closing while it
    /// sends ends its holds: their departure lands in the next batch).
    pub fn within(&self, context: &Context, adopt: impl FnOnce(&Context) + 'static) {
        if self.commit.borrow().sending {
            // Deferred: it runs as the next commit, so it needs to own what it captures.
            let mut adopt: Option<Box<dyn FnOnce(&Context)>> = Some(Box::new(adopt));
            self.later.borrow_mut().push(Box::new(move |context| {
                if let Some(adopt) = adopt.take() {
                    adopt(context);
                }
            }));
            return;
        }
        if self.running.get() {
            adopt(context);
        } else {
            self.commit(context, || adopt(context));
        }
    }

    /// Runs `adopt` in one commit on the next microtask, together with every other `soon` until then
    /// (changes arriving outside any commit: one batch for all of them).
    ///
    /// The owner calls [`Batch::flush_soon`]; this port has no microtask queue of its own.
    pub fn soon(&self, adopt: impl FnOnce(&Context) + 'static) {
        let mut soon = self.soon.borrow_mut();
        match &mut *soon {
            Some(queued) => queued.push(Box::new(adopt)),
            None => *soon = Some(vec![Box::new(adopt)]),
        }
    }

    /// Whether `soon` is waiting for its commit: the microtask that has not run yet.
    pub fn soon_pending(&self) -> bool {
        self.soon.borrow().is_some()
    }

    /// The microtask `soon` queues: one commit with every change collected until now.
    pub fn flush_soon(&self, context: &Context) {
        let Some(soon) = self.soon.borrow_mut().take() else {
            return;
        };
        self.commit(context, || {
            for adopt in soon {
                adopt(context);
            }
        });
    }

    /// Lists a watched source the current commit changed, once (a source listed twice would deliver two
    /// frames of one member in one commit).
    pub fn changed(&self, source: Rc<dyn Delivered>) {
        let mut commit = self.commit.borrow_mut();
        if commit
            .changed
            .iter()
            .any(|listed| std::ptr::addr_eq(Rc::as_ptr(listed), Rc::as_ptr(&source)))
        {
            return;
        }
        commit.changed.push(source);
    }

    /// Lists `flush` to run at the end of the current commit, after its deliveries (a link sending what
    /// they fed it).
    pub fn flushing(&self, flush: impl FnMut(&Context) + 'static) {
        self.commit.borrow_mut().flushes.push(Box::new(flush));
    }

    /// The ops a frame of this commit made for `before` to `after`, kept for the next frame of the same
    /// two values (`make` runs only the first time).
    pub fn diff(
        &self,
        before: &JsonValue,
        after: &JsonValue,
        make: impl FnOnce() -> Vec<Op>,
    ) -> Rc<Vec<Op>> {
        let mut commit = self.commit.borrow_mut();
        if let Some(ops) = commit.diffs.get(before, after) {
            return ops;
        }
        let ops = Rc::new(make());
        commit
            .diffs
            .set(before.clone(), after.clone(), Rc::clone(&ops));
        ops
    }

    /// How many diffs the current commit's frames made: a test's view of the shared-diff cache.
    pub fn diff_count(&self) -> usize {
        self.commit.borrow().diffs.entries.len()
    }

    /// How many sources the current commit listed and delivered.
    /// Which commit is running; it changes with every commit, including one a flush defers.
    #[must_use]
    pub fn commit_serial(&self) -> u64 {
        self.commit_serial.get()
    }

    pub fn delivered_count(&self) -> usize {
        self.last_delivered.get()
    }

    /// How many sources every commit so far delivered.
    pub fn deliveries(&self) -> usize {
        self.delivered.get()
    }

    /// How many flushes the current commit collected.
    pub fn flush_count(&self) -> usize {
        self.commit.borrow().flushes.len()
    }

    /// Counts one unit of derive or registry work on the host's metrics (a lazy read has no context to
    /// count through, which is why the batch holds the adapter).
    pub fn count(&self, name: &'static str) {
        let metrics = self.metrics.borrow().clone();
        let Some(metrics) = metrics else {
            return;
        };
        let mut counters = self.counters.borrow_mut();
        let found = counters
            .iter()
            .find(|(candidate, _)| *candidate == name)
            .map(|(_, counter)| Rc::clone(counter));
        let counter = match found {
            Some(counter) => counter,
            None => {
                let made = metrics.counter(name, InstrumentOptions::default());
                counters.push((name, Rc::clone(&made)));
                made
            }
        };
        counter.add(1.0, SpanAttributes::new());
    }

    /// Drops every listed source: an owner that ended its sources before the commit could deliver them.
    pub fn clear(&self) {
        self.commit.borrow_mut().changed.clear();
    }
}

/// Whether two values are the same object (or the same scalar): `===`.
///
/// The original keys its diff cache by `===`, which is identity for a container and value for a scalar.
/// Two structurally equal objects are two keys there.
pub fn same_identity(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Object(left), JsonValue::Object(right)) => Rc::ptr_eq(left, right),
        (JsonValue::Array(left), JsonValue::Array(right)) => Rc::ptr_eq(left, right),
        (left, right) => left == right,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;

    /// A source that records its deliveries.
    struct Source {
        label: &'static str,
        delivered: Rc<RefCell<Vec<&'static str>>>,
    }

    impl Delivered for Source {
        fn deliver(&self, _context: &Context) {
            self.delivered.borrow_mut().push(self.label);
        }
    }

    fn source(label: &'static str, log: &Rc<RefCell<Vec<&'static str>>>) -> Rc<Source> {
        Rc::new(Source {
            label,
            delivered: Rc::clone(log),
        })
    }

    #[test]
    fn a_commit_delivers_each_listed_source_once_in_the_order_it_first_changed() {
        let batch = Rc::new(Batch::new());
        let delivered = Rc::new(RefCell::new(Vec::new()));
        let a = source("a", &delivered);
        let b = source("b", &delivered);
        batch.commit(&background_context(), || {
            batch.changed(Rc::clone(&a) as Rc<dyn Delivered>);
            batch.changed(Rc::clone(&b) as Rc<dyn Delivered>);
            batch.changed(Rc::clone(&a) as Rc<dyn Delivered>);
        });
        assert_eq!(*delivered.borrow(), vec!["a", "b"]);
        // Delivered, so a second commit delivers nothing and the list is empty.
        batch.commit(&background_context(), || {});
        assert_eq!(*delivered.borrow(), vec!["a", "b"]);
        assert_eq!(batch.deliveries(), 2);
        assert_eq!(batch.delivered_count(), 0);
    }

    #[test]
    fn a_call_inside_a_commit_is_refused_as_reentrant_and_nests() {
        let batch = Batch::new();
        assert!(batch.assert_outside("tx").is_ok());
        batch.commit(&background_context(), || {
            let error = batch.assert_outside("tx").expect_err("reentrant");
            assert_eq!(error.code(), Some("invalid"));
            assert_eq!(error.reason(), Some("reentrant"));
            // Nested commits are allowed: a change inside an adoption lands in this batch.
            batch.commit(&background_context(), || {
                assert!(batch.assert_outside("watch").is_err());
                assert!(batch.assert_not_computing("writable.set").is_ok());
            });
        });
        assert!(batch.assert_outside("tx").is_ok());
        assert!(!batch.running());
    }

    #[test]
    fn a_change_is_refused_inside_a_pure_compute_and_allowed_inside_a_commit() {
        let batch = Batch::new();
        batch.compute(|| {
            assert!(batch.assert_not_computing("writable.set").is_err());
            batch.commit(&background_context(), || {
                assert!(batch.assert_not_computing("writable.set").is_ok());
            });
        });
        assert!(!batch.computing());
        assert!(batch.assert_not_computing("writable.set").is_ok());
    }

    #[test]
    fn a_flush_runs_after_the_deliveries_it_was_collected_with() {
        let batch = Rc::new(Batch::new());
        let order = Rc::new(RefCell::new(Vec::new()));
        struct Listed(Rc<RefCell<Vec<&'static str>>>);
        impl Delivered for Listed {
            fn deliver(&self, _context: &Context) {
                self.0.borrow_mut().push("deliver");
            }
        }
        let flushed = Rc::clone(&order);
        batch.commit(&background_context(), || {
            batch.changed(Rc::new(Listed(Rc::clone(&order))) as Rc<dyn Delivered>);
            batch.flushing(move |_context| flushed.borrow_mut().push("flush"));
        });
        assert_eq!(*order.borrow(), vec!["deliver", "flush"]);
    }

    #[test]
    fn a_change_made_while_the_flushes_send_is_the_next_commit() {
        let batch = Rc::new(Batch::new());
        let order = Rc::new(RefCell::new(Vec::new()));
        let flushed = Rc::clone(&order);
        let deferring = Rc::clone(&batch);
        let deferred = Rc::clone(&order);
        batch.commit(&background_context(), || {
            batch.flushing(move |context| {
                flushed.borrow_mut().push("flush");
                // A link closing while it sends: its holds' departure lands in the next commit.
                let deferred = Rc::clone(&deferred);
                deferring.within(context, move |_context| deferred.borrow_mut().push("next"));
            });
        });
        assert_eq!(*order.borrow(), vec!["flush", "next"]);
    }

    #[test]
    fn a_diff_of_the_same_two_values_is_made_once_per_commit() {
        let batch = Batch::new();
        let before = JsonValue::object([(Rc::from("a"), JsonValue::number(1.0))]);
        let after = JsonValue::object([(Rc::from("a"), JsonValue::number(2.0))]);
        let made = Rc::new(Cell::new(0));
        batch.commit(&background_context(), || {
            let counted = Rc::clone(&made);
            let first = batch.diff(&before, &after, move || {
                counted.set(counted.get() + 1);
                vec![Op::Replace(JsonValue::number(2.0))]
            });
            let counted = Rc::clone(&made);
            let second = batch.diff(&before, &after, move || {
                counted.set(counted.get() + 1);
                Vec::new()
            });
            assert!(Rc::ptr_eq(&first, &second));
        });
        assert_eq!(made.get(), 1);
        // The cache goes with the commit.
        assert_eq!(batch.diff_count(), 0);
    }

    #[test]
    fn soon_queues_one_commit_for_every_change_until_the_microtask_runs() {
        let batch = Rc::new(Batch::new());
        let order = Rc::new(RefCell::new(Vec::new()));
        let first = Rc::clone(&order);
        batch.soon(move |_context| first.borrow_mut().push("a"));
        let second = Rc::clone(&order);
        batch.soon(move |_context| second.borrow_mut().push("b"));
        assert!(batch.soon_pending());
        batch.flush_soon(&background_context());
        assert_eq!(*order.borrow(), vec!["a", "b"]);
        assert!(!batch.soon_pending());
    }

    #[test]
    fn a_reported_error_reaches_the_host_and_a_listener_error_is_tagged() {
        let adapter = dpi_telemetry::InMemoryTelemetryContext::new();
        let batch = Batch::with_metrics(adapter.metrics_capability());
        let seen = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&seen);
        batch.set_report(move |error| {
            recorded
                .borrow_mut()
                .push(format!("{}:{}", error.kind(), error.message()));
        });
        batch.report_listener(Rc::from("threw"));
        batch.report(BatchError::DeliveryFailed(Rc::from("no json")));
        assert_eq!(
            *seen.borrow(),
            vec!["listener_error:threw", "delivery_failed:no json"]
        );
    }

    #[test]
    fn a_counted_derive_reaches_the_adapters_metrics_once_per_instrument() {
        let adapter = dpi_telemetry::InMemoryTelemetryContext::new();
        let batch = Batch::with_metrics(adapter.metrics_capability());
        for _ in 0..3 {
            batch.count("chord.derive.computes");
        }
        batch.count("chord.derive.diffs");
        // The adapter is a recorder: one measurement per `add`, not a running total per instrument.
        // Three counts and one diff reach it as four measurements, and the counts sum to three.
        let recorded = adapter.get_metrics();
        let computes: Vec<f64> = recorded
            .iter()
            .filter(|metric| metric.name == "chord.derive.computes")
            .map(|metric| metric.value)
            .collect();
        assert_eq!(computes.len(), 3, "one measurement per count");
        assert_eq!(computes.iter().sum::<f64>(), 3.0);
        assert_eq!(recorded.len(), 4);
    }
}
