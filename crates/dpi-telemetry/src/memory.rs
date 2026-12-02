// The reference adapter: records spans and measurements in process memory and reads them back.
//
// State is one `Rc<RefCell<MemoryState>>` shared by the recorder, its span objects and its metrics
// and propagation objects, which is what the original gets from closing over one object. The
// workspace's TUI is single-threaded `Rc<RefCell<..>>` throughout (`dpi-tui/src/tui.rs` says so in its
// module comment), and nothing in this contract is used across threads: a span handle is passed down
// a call tree on one task. `Arc<Mutex<..>>` would buy `Send` for a handle whose callbacks, futures
// and `Rc<dyn ..>` capabilities are not `Send` anyway, so it would be a lock without a user. A caller
// that needs telemetry on another thread sends the carrier - a plain string map - and extracts it
// there.
//
// There is no reference cycle. The recorder owns the state and the two capability objects; the
// capability objects hold a `Weak` back to the recorder's shared data; a span holds the shared data
// and its own record, and a record never points at a handle. The original relies on the GC for this,
// and `Arc`-style strong cycles would leak instead.
//
// ## Deviations from the original
//
// * **The scope is not a cryptographic UUID.** `crypto.randomUUID()` has no `std` equivalent, and the
//   value only has to be unique per recorder, so it is `dpi-<pid>-<nanos>-<counter>` unless the caller
//   passes one. [`InMemoryTelemetryContext::with_scope`] pins it, which is also how the oracle
//   fixture gets deterministic carriers.
// * **The clock is a parameter.** `telemetryNow()` reads the platform clock through
//   [`crate::clock::ClockSource`]; a caller that wants a fixed clock builds the recorder with
//   [`InMemoryTelemetryContext::with_clock_and_scope`].
// * **Attributes cannot be `undefined`.** The original's `SpanAttributes` allows a key whose value is
//   `undefined` and drops it on copy. Rust's [`SpanAttributes`] has no such value, so the rule is not
//   representable rather than skipped.
// * **A parent is a context, not a span.** The original's extracted parent is a `TelemetryContext`.
//   Here it is a [`ContextHandle`]; only spans are [`SpanHandle`]s, which keeps "a link targets a
//   span" true by construction.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use crate::attributes::{ScalarValue, SpanAttributes};
use crate::carrier::TelemetryCarrier;
use crate::clock::{AnchoredClock, default_clock, microseconds};
use crate::context::{
    ContextHandle, SpanHandle, SpanLink, SpanOptions, TelemetryContext, TelemetrySpan,
};
use crate::js;
use crate::metrics::{
    HistogramOptions, InstrumentOptions, MetricKind, TelemetryCounter, TelemetryHistogram,
    TelemetryMetrics, TelemetryUpDownCounter,
};
use crate::propagation::TelemetryPropagation;
use crate::recorded::{
    RecordedTelemetryEvent, RecordedTelemetryLink, RecordedTelemetryMeasurement,
    RecordedTelemetrySpan,
};
use crate::status::{SpanError, SpanStatus};
use crate::store::{
    MetricQuery, StoredMetric, StoredSpan, StoredSpanEvent, StoredSpanLink, StoredTrace,
    TelemetryStore, TracePage, TraceQuery,
};

/// The carrier key holding the recorder's scope.
const SCOPE_KEY: &str = "dpi-memory-scope";
/// The carrier key holding the span's local id.
const SPAN_KEY: &str = "dpi-memory-span";
/// The carrier key holding the trace id.
const TRACE_KEY: &str = "dpi-memory-trace";

/// The default page size of [`TelemetryStore::find_traces`].
const DEFAULT_PAGE: usize = 20;

/// The width of a measurement interval: ten seconds, as the original buckets them.
const INTERVAL_MS: f64 = 10_000.0;

/// A measurement as recorded, with the interval start it belongs to.
struct IntervalMeasurement {
    interval_ms: f64,
    measurement: RecordedTelemetryMeasurement,
}

/// One span's mutable record.
struct SpanRecord {
    started_ms: f64,
    /// `performance.now()` at the start, so an end time is `started + monotonic delta` and a
    /// wall-clock step mid-span cannot pull the two apart.
    clock_ms: f64,
    ended_ms: Option<f64>,
    id: u64,
    parent_id: Option<u64>,
    context: TelemetryCarrier,
    parent_context: Option<TelemetryCarrier>,
    links: Vec<RecordedTelemetryLink>,
    name: String,
    attributes: SpanAttributes,
    events: Vec<(f64, String, SpanAttributes)>,
    status: SpanStatus,
    explicit_status: bool,
    settled: bool,
    end_sequence: Option<u64>,
}

/// Everything one recorder owns.
struct MemoryState {
    scope: String,
    spans: Vec<Rc<RefCell<SpanRecord>>>,
    measurements: Vec<IntervalMeasurement>,
    next_span_id: u64,
    next_end_sequence: u64,
}

/// The data the recorder, its spans and its capabilities share.
struct Shared {
    state: Rc<RefCell<MemoryState>>,
    clock: Rc<AnchoredClock>,
    scope: String,
    /// Created with the shared data and held strongly, so every context hands out the same object:
    /// capability identity is observable, as the original's `context.metrics === other.metrics` is.
    metrics: Rc<InMemoryMetrics>,
    propagation: Rc<InMemoryPropagation>,
}

impl Shared {
    fn new(clock: Rc<AnchoredClock>, scope: String) -> Rc<Shared> {
        Rc::new_cyclic(|weak| Shared {
            state: Rc::new(RefCell::new(MemoryState {
                scope: scope.clone(),
                spans: Vec::new(),
                measurements: Vec::new(),
                next_span_id: 1,
                next_end_sequence: 1,
            })),
            clock,
            scope,
            metrics: Rc::new(InMemoryMetrics(weak.clone())),
            propagation: Rc::new(InMemoryPropagation(weak.clone())),
        })
    }
}

/// The reference adapter: records spans in process memory.
///
/// Create a fresh instance to isolate tests or independent recording scopes. Storage is unbounded
/// and process-local, and the recorder is an ordinary [`TelemetryContext`]; it also implements
/// [`TelemetryMetrics`], [`TelemetryPropagation`] and [`TelemetryStore`], which the original's one
/// class does too.
pub struct InMemoryTelemetryContext {
    shared: Rc<Shared>,
}

impl InMemoryTelemetryContext {
    /// A recorder with a fresh scope and the shared anchored clock.
    pub fn new() -> InMemoryTelemetryContext {
        InMemoryTelemetryContext::with_scope(fresh_scope())
    }

    /// A recorder whose carriers carry `scope`.
    ///
    /// The scope is what makes two recorders' carriers distinguishable; a fixed one is how a test
    /// gets reproducible carriers.
    pub fn with_scope(scope: impl Into<String>) -> InMemoryTelemetryContext {
        InMemoryTelemetryContext::with_clock_and_scope(default_clock(), scope)
    }

    /// A recorder that stamps times from `clock` and uses `scope` for its carriers.
    pub fn with_clock_and_scope(
        clock: Rc<AnchoredClock>,
        scope: impl Into<String>,
    ) -> InMemoryTelemetryContext {
        InMemoryTelemetryContext {
            shared: Shared::new(clock, scope.into()),
        }
    }

    /// The scope this recorder's carriers carry.
    pub fn scope(&self) -> &str {
        &self.shared.scope
    }

    /// The metrics capability, as the owned handle a context exposes.
    pub fn metrics_capability(&self) -> Rc<dyn TelemetryMetrics> {
        self.shared.metrics.clone()
    }

    /// The propagation capability, as the owned handle a context exposes.
    pub fn propagation_capability(&self) -> Rc<dyn TelemetryPropagation> {
        self.shared.propagation.clone()
    }

    /// Runs `callback` with a root span, settling it when the callback returns.
    ///
    /// The original's `telemetry.startSpan(options, callback)`, where the host holds the adapter
    /// rather than a context handle.
    pub fn span<T>(&self, options: SpanOptions, callback: impl FnOnce(&SpanHandle) -> T) -> T {
        self.root().span(options, callback)
    }

    /// Runs `callback` with a root span, recording `Err` as an error status.
    pub fn span_result<T, E: crate::context::SpanFailure>(
        &self,
        options: SpanOptions,
        callback: impl FnOnce(&SpanHandle) -> Result<T, E>,
    ) -> Result<T, E> {
        self.root().span_result(options, callback)
    }

    /// A root context handle for this recorder, for code that takes a [`ContextHandle`].
    pub fn root(&self) -> ContextHandle {
        ContextHandle::new(Rc::new(RecorderContext {
            shared: self.shared.clone(),
        }))
    }

    /// Returns detached measurements in recording order, without aggregation.
    pub fn get_metrics(&self) -> Vec<RecordedTelemetryMeasurement> {
        self.shared
            .state
            .borrow()
            .measurements
            .iter()
            .map(|entry| entry.measurement.clone())
            .collect()
    }

    /// Returns detached span snapshots in span-start order.
    pub fn get_spans(&self) -> Vec<RecordedTelemetrySpan> {
        self.shared
            .state
            .borrow()
            .spans
            .iter()
            .map(|span| {
                let span = span.borrow();
                RecordedTelemetrySpan {
                    id: span.id,
                    parent_id: span.parent_id,
                    context: span.context.clone(),
                    parent_context: span.parent_context.clone(),
                    links: span.links.clone(),
                    name: span.name.clone(),
                    attributes: span.attributes.detached(),
                    events: span
                        .events
                        .iter()
                        .map(|(_, name, attributes)| RecordedTelemetryEvent {
                            name: name.clone(),
                            attributes: attributes.detached(),
                        })
                        .collect(),
                    status: span.status.clone(),
                    settled: span.settled,
                    end_sequence: span.end_sequence,
                }
            })
            .collect()
    }

    /// Settled spans, ordered by start time then by globally unique id.
    fn stored_spans(&self) -> Vec<StoredSpan> {
        let mut spans: Vec<StoredSpan> = self
            .shared
            .state
            .borrow()
            .spans
            .iter()
            .filter_map(|span| {
                let span = span.borrow();
                if !span.settled {
                    return None;
                }
                let trace_id = span.context.get(TRACE_KEY).unwrap_or_default().to_string();
                Some(StoredSpan {
                    id: carrier_id(&span.context),
                    trace_id,
                    parent_id: span.parent_context.as_ref().map(carrier_id),
                    name: span.name.clone(),
                    started_ms: span.started_ms,
                    ended_ms: span.ended_ms.unwrap_or(span.started_ms),
                    attributes: span.attributes.detached(),
                    events: span
                        .events
                        .iter()
                        .map(|(time_ms, name, attributes)| StoredSpanEvent {
                            name: name.clone(),
                            time_ms: *time_ms,
                            attributes: attributes.detached(),
                        })
                        .collect(),
                    links: span
                        .links
                        .iter()
                        .map(|link| StoredSpanLink {
                            trace_id: link.context.get(TRACE_KEY).unwrap_or_default().to_string(),
                            span_id: carrier_id(&link.context),
                            attributes: link.attributes.detached(),
                        })
                        .collect(),
                    status: span.status.clone(),
                })
            })
            .collect();
        spans.sort_by(|left, right| {
            left.started_ms
                .partial_cmp(&right.started_ms)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.id.cmp(&right.id))
        });
        spans
    }
}

impl Default for InMemoryTelemetryContext {
    fn default() -> InMemoryTelemetryContext {
        InMemoryTelemetryContext::new()
    }
}

impl std::fmt::Debug for InMemoryTelemetryContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InMemoryTelemetryContext")
            .field("scope", &self.shared.scope)
            .finish_non_exhaustive()
    }
}

impl TelemetryContext for InMemoryTelemetryContext {
    fn start_span(&self, options: SpanOptions) -> SpanHandle {
        start_span(&self.shared, None, options)
    }

    fn metrics(&self) -> Option<Rc<dyn TelemetryMetrics>> {
        Some(self.shared.metrics.clone())
    }

    fn propagation(&self) -> Option<Rc<dyn TelemetryPropagation>> {
        Some(self.shared.propagation.clone())
    }
}

impl TelemetryPropagation for InMemoryTelemetryContext {
    fn inject(&self, context: &dyn TelemetryContext) -> Option<TelemetryCarrier> {
        context.carrier()
    }

    fn extract(&self, carrier: Option<&TelemetryCarrier>) -> ContextHandle {
        extract_context(&self.shared, carrier)
    }
}

impl TelemetryMetrics for InMemoryTelemetryContext {
    fn counter(&self, name: &str, options: InstrumentOptions) -> Rc<dyn TelemetryCounter> {
        TelemetryMetrics::counter(&*self.shared.metrics, name, options)
    }

    fn up_down_counter(
        &self,
        name: &str,
        options: InstrumentOptions,
    ) -> Rc<dyn TelemetryUpDownCounter> {
        TelemetryMetrics::up_down_counter(&*self.shared.metrics, name, options)
    }

    fn histogram(&self, name: &str, options: HistogramOptions) -> Rc<dyn TelemetryHistogram> {
        TelemetryMetrics::histogram(&*self.shared.metrics, name, options)
    }
}

impl TelemetryStore for InMemoryTelemetryContext {
    /// Returns complete locally recorded traces, newest trace start first.
    fn find_traces(&self, query: TraceQuery) -> TracePage {
        let limit = query.limit.unwrap_or(DEFAULT_PAGE);
        let after = query.cursor.as_deref().and_then(parse_cursor);
        let stored = self.stored_spans();

        // Grouping keeps first-seen order of a trace id; the sort below replaces it.
        let mut grouped: Vec<(String, Vec<StoredSpan>)> = Vec::new();
        for span in stored {
            match grouped.iter_mut().find(|(id, _)| *id == span.trace_id) {
                Some((_, spans)) => spans.push(span),
                None => grouped.push((span.trace_id.clone(), vec![span])),
            }
        }

        let mut matches: Vec<(String, Vec<StoredSpan>)> = grouped
            .into_iter()
            .filter(|(trace_id, spans)| {
                let first = &spans[0];
                let name_ok = query.name.as_deref().is_none_or(|name| first.name == name);
                let start_min_ok = query.start_min.is_none_or(|min| first.started_ms >= min);
                let start_max_ok = query.start_max.is_none_or(|max| first.started_ms <= max);
                let after_ok = match &after {
                    None => true,
                    Some((started, id)) => {
                        first.started_ms < *started
                            || (first.started_ms == *started && trace_id.as_str() > id.as_str())
                    }
                };
                let errors_ok = !query.errors || spans.iter().any(|span| span.status.is_error());
                let attributes_ok = query.attributes.is_empty()
                    || spans.iter().any(|span| {
                        query
                            .attributes
                            .iter()
                            .all(|(key, value)| match span.attributes.get(key) {
                                Some(attribute) => value.strict_equals(attribute),
                                None => false,
                            })
                    });
                name_ok && start_min_ok && start_max_ok && after_ok && errors_ok && attributes_ok
            })
            .collect();

        matches.sort_by(|(left_id, left_spans), (right_id, right_spans)| {
            right_spans[0]
                .started_ms
                .partial_cmp(&left_spans[0].started_ms)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left_id.as_str().cmp(right_id.as_str()))
        });

        let more = matches.len() > limit;
        let traces: Vec<StoredTrace> = matches
            .into_iter()
            .take(limit)
            .map(|(trace_id, spans)| StoredTrace { trace_id, spans })
            .collect();
        let cursor = if more {
            traces.last().map(|trace| {
                let first = &trace.spans[0];
                format!(
                    "[{},{}]",
                    js::number_to_string(first.started_ms),
                    js::quote(&trace.trace_id)
                )
            })
        } else {
            None
        };
        TracePage { traces, cursor }
    }

    fn get_trace(&self, trace_id: &str) -> Option<StoredTrace> {
        let spans: Vec<StoredSpan> = self
            .stored_spans()
            .into_iter()
            .filter(|span| span.trace_id == trace_id)
            .collect();
        if spans.is_empty() {
            return None;
        }
        Some(StoredTrace {
            trace_id: trace_id.to_string(),
            spans,
        })
    }

    /// Reads raw measurements as count-one rows, without changing [`Self::get_metrics`] snapshots.
    fn find_metrics(&self, query: MetricQuery) -> Vec<StoredMetric> {
        self.shared
            .state
            .borrow()
            .measurements
            .iter()
            .filter(|entry| {
                let measurement = &entry.measurement;
                measurement.name == query.name
                    && query.start_min.is_none_or(|min| entry.interval_ms >= min)
                    && query.start_max.is_none_or(|max| entry.interval_ms <= max)
                    && query.attributes.iter().all(|(key, value)| {
                        measurement
                            .attributes
                            .get(key)
                            .is_some_and(|attribute| value.strict_equals(attribute))
                    })
            })
            .map(|entry| {
                let measurement = &entry.measurement;
                StoredMetric {
                    interval_ms: entry.interval_ms,
                    name: measurement.name.clone(),
                    kind: measurement.kind,
                    unit: measurement.unit.clone(),
                    attributes: measurement.attributes.detached(),
                    count: 1.0,
                    sum: measurement.value,
                    min: measurement.value,
                    max: measurement.value,
                }
            })
            .collect()
    }
}

/// The recorder as a plain context object.
struct RecorderContext {
    shared: Rc<Shared>,
}

impl TelemetryContext for RecorderContext {
    fn start_span(&self, options: SpanOptions) -> SpanHandle {
        start_span(&self.shared, None, options)
    }

    fn metrics(&self) -> Option<Rc<dyn TelemetryMetrics>> {
        Some(self.shared.metrics.clone())
    }

    fn propagation(&self) -> Option<Rc<dyn TelemetryPropagation>> {
        Some(self.shared.propagation.clone())
    }
}

/// How a child span continues from a parent.
struct ParentLink {
    context: TelemetryCarrier,
    /// The parent's id here, when the carrier's scope is this recorder's.
    local_id: Option<u64>,
    /// The parent's record, when it is one of this recorder's spans.
    record: Option<Rc<RefCell<SpanRecord>>>,
}

/// A parent recovered from a carrier: this recorder continues work whose parent is elsewhere.
struct ExtractedParent {
    shared: Rc<Shared>,
    context: TelemetryCarrier,
    local_id: Option<u64>,
    record: Option<Rc<RefCell<SpanRecord>>>,
}

impl TelemetryContext for ExtractedParent {
    fn start_span(&self, options: SpanOptions) -> SpanHandle {
        start_span(
            &self.shared,
            Some(ParentLink {
                context: self.context.clone(),
                local_id: self.local_id,
                record: self.record.clone(),
            }),
            options,
        )
    }

    fn carrier(&self) -> Option<TelemetryCarrier> {
        Some(self.context.clone())
    }

    fn metrics(&self) -> Option<Rc<dyn TelemetryMetrics>> {
        Some(self.shared.metrics.clone())
    }

    fn propagation(&self) -> Option<Rc<dyn TelemetryPropagation>> {
        Some(self.shared.propagation.clone())
    }
}

/// A span the recorder owns.
struct InMemorySpan {
    shared: Rc<Shared>,
    record: Rc<RefCell<SpanRecord>>,
}

impl TelemetryContext for InMemorySpan {
    fn start_span(&self, options: SpanOptions) -> SpanHandle {
        let (context, id) = {
            let record = self.record.borrow();
            (record.context.clone(), record.id)
        };
        start_span(
            &self.shared,
            Some(ParentLink {
                context,
                local_id: Some(id),
                record: Some(self.record.clone()),
            }),
            options,
        )
    }

    fn carrier(&self) -> Option<TelemetryCarrier> {
        Some(self.record.borrow().context.clone())
    }

    fn metrics(&self) -> Option<Rc<dyn TelemetryMetrics>> {
        Some(self.shared.metrics.clone())
    }

    fn propagation(&self) -> Option<Rc<dyn TelemetryPropagation>> {
        Some(self.shared.propagation.clone())
    }
}

impl TelemetrySpan for InMemorySpan {
    fn add_link(&self, link: SpanLink) {
        let mut record = self.record.borrow_mut();
        if record.settled {
            return;
        }
        // A link to a root, a no-op context or a foreign context has no carrier and is dropped,
        // which is the original's `copyLink` returning `undefined`.
        if let Some(context) = link.context.carrier() {
            record.links.push(RecordedTelemetryLink {
                context,
                attributes: link.attributes.detached(),
            });
        }
    }

    fn add_event(&self, name: &str, attributes: SpanAttributes) {
        let mut record = self.record.borrow_mut();
        if record.settled {
            return;
        }
        let now = self.shared.clock.source().monotonic_ms();
        let time_ms = microseconds(now - record.clock_ms);
        record
            .events
            .push((time_ms, name.to_string(), attributes.detached()));
    }

    fn set_attributes(&self, attributes: SpanAttributes) {
        let mut record = self.record.borrow_mut();
        if record.settled {
            return;
        }
        record.attributes.merge(&attributes);
    }

    fn set_status(&self, status: SpanStatus) {
        let mut record = self.record.borrow_mut();
        if record.settled {
            return;
        }
        record.status = status;
        record.explicit_status = true;
    }

    fn record_failure(&self, error: SpanError) {
        let mut record = self.record.borrow_mut();
        if record.settled || record.explicit_status {
            return;
        }
        record.status = SpanStatus::Error { error: Some(error) };
    }

    fn end(&self) {
        let mut record = self.record.borrow_mut();
        if record.settled {
            return;
        }
        // A panic has no value to copy, so the original's `error instanceof Error ? detail : bare`
        // becomes `bare`. `panicking()` also covers an `end` in a `Drop` that runs while unwinding.
        if std::thread::panicking() && !record.explicit_status {
            record.status = SpanStatus::error();
        }
        let now = self.shared.clock.source().monotonic_ms();
        record.ended_ms = Some(microseconds(record.started_ms + now - record.clock_ms));
        record.settled = true;
        let mut state = self.shared.state.borrow_mut();
        record.end_sequence = Some(state.next_end_sequence);
        state.next_end_sequence += 1;
    }
}

/// A span that records nothing: the original's inert fallback for a child of a settled span.
///
/// It keeps the capabilities, because the original's does, and starts further inert children. It has
/// no carrier, so a link to it is dropped.
struct InertSpan {
    shared: Rc<Shared>,
}

impl TelemetryContext for InertSpan {
    fn start_span(&self, _options: SpanOptions) -> SpanHandle {
        SpanHandle::new(Rc::new(InertSpan {
            shared: self.shared.clone(),
        }))
    }

    fn metrics(&self) -> Option<Rc<dyn TelemetryMetrics>> {
        Some(self.shared.metrics.clone())
    }

    fn propagation(&self) -> Option<Rc<dyn TelemetryPropagation>> {
        Some(self.shared.propagation.clone())
    }
}

impl TelemetrySpan for InertSpan {
    fn add_link(&self, _link: SpanLink) {}
    fn add_event(&self, _name: &str, _attributes: SpanAttributes) {}
    fn set_attributes(&self, _attributes: SpanAttributes) {}
    fn set_status(&self, _status: SpanStatus) {}
    fn end(&self) {}
}

/// Starts a child span of `parent`, or a root when it is absent.
fn start_span(shared: &Rc<Shared>, parent: Option<ParentLink>, options: SpanOptions) -> SpanHandle {
    // A settled parent cannot admit a child; the original falls back to an inert span rather than
    // record a child that could never be linked into a complete trace.
    if parent
        .as_ref()
        .and_then(|link| link.record.as_ref())
        .is_some_and(|record| record.borrow().settled)
    {
        return SpanHandle::new(Rc::new(InertSpan {
            shared: shared.clone(),
        }));
    }

    let name = options.name;
    let attributes = options.attributes.detached();
    let mut links = Vec::new();
    for link in &options.links {
        if let Some(context) = link.context.carrier() {
            links.push(RecordedTelemetryLink {
                context,
                attributes: link.attributes.detached(),
            });
        }
    }

    let inherited_trace = parent
        .as_ref()
        .and_then(|link| link.context.get(TRACE_KEY).map(str::to_string));
    let parent_context = parent.as_ref().map(|link| link.context.clone());
    let parent_id = parent.as_ref().and_then(|link| link.local_id);
    let started_ms = shared.clock.telemetry_now();
    let clock_ms = shared.clock.source().monotonic_ms();

    let (id, scope) = {
        let mut state = shared.state.borrow_mut();
        let id = state.next_span_id;
        state.next_span_id += 1;
        (id, state.scope.clone())
    };

    let trace_id = inherited_trace.unwrap_or_else(|| format!("{scope}:{id}"));
    let context = TelemetryCarrier::from_entries([
        (SCOPE_KEY, scope),
        (SPAN_KEY, id.to_string()),
        (TRACE_KEY, trace_id),
    ]);

    let record = Rc::new(RefCell::new(SpanRecord {
        started_ms,
        clock_ms,
        ended_ms: None,
        id,
        parent_id,
        context,
        parent_context,
        links,
        name,
        attributes,
        events: Vec::new(),
        status: SpanStatus::Ok,
        explicit_status: false,
        settled: false,
        end_sequence: None,
    }));

    shared.state.borrow_mut().spans.push(record.clone());
    SpanHandle::new(Rc::new(InMemorySpan {
        shared: shared.clone(),
        record,
    }))
}

/// Recovers a parent context from a carrier, or returns the recorder's root.
fn extract_context(shared: &Rc<Shared>, carrier: Option<&TelemetryCarrier>) -> ContextHandle {
    let Some(carrier) = carrier else {
        return ContextHandle::new(Rc::new(RecorderContext {
            shared: shared.clone(),
        }));
    };
    let (Some(scope), Some(span), Some(trace_id)) = (
        carrier.get(SCOPE_KEY),
        carrier.get(SPAN_KEY),
        carrier.get(TRACE_KEY),
    ) else {
        return ContextHandle::new(Rc::new(RecorderContext {
            shared: shared.clone(),
        }));
    };
    let context = TelemetryCarrier::from_entries([
        (SCOPE_KEY, scope),
        (SPAN_KEY, span),
        (TRACE_KEY, trace_id),
    ]);
    // Only a span of this recorder can have a local id and a live record. An external string is
    // taken as an opaque id, which is the original's `Number(span)` on a scope match and `null`
    // otherwise.
    let local_id = if scope == shared.scope {
        span.parse::<u64>().ok()
    } else {
        None
    };
    let record = local_id.and_then(|id| {
        shared
            .state
            .borrow()
            .spans
            .iter()
            .find(|record| record.borrow().id == id)
            .cloned()
    });
    ContextHandle::new(Rc::new(ExtractedParent {
        shared: shared.clone(),
        context,
        local_id,
        record,
    }))
}

/// `<scope>:<span id>`, the globally unique span id a stored span carries.
fn carrier_id(carrier: &TelemetryCarrier) -> String {
    format!(
        "{}:{}",
        carrier.get(SCOPE_KEY).unwrap_or_default(),
        carrier.get(SPAN_KEY).unwrap_or_default()
    )
}

/// Parses `[<startedMs>,<traceId>]`, the opaque cursor a previous page returned.
///
/// The original uses `JSON.parse` and trusts the shape, because the value came from its own page.
/// The equivalent here is a parser for exactly that shape; anything else means "no cursor", which
/// restarts the page rather than panicking on a value a caller could have constructed.
fn parse_cursor(cursor: &str) -> Option<(f64, String)> {
    let body = cursor.strip_prefix('[')?.strip_suffix(']')?;
    let (started, rest) = body.split_once(',')?;
    let started: f64 = started.trim().parse().ok()?;
    let (quoted, tail) = rest.strip_prefix('"')?.rsplit_once('"')?;
    if !tail.is_empty() {
        return None;
    }
    Some((started, unescape(quoted)?))
}

/// Undoes `JSON.stringify`'s string escapes, for a trace id inside a cursor.
fn unescape(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        match chars.next()? {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'u' => {
                let mut code = 0u32;
                for _ in 0..4 {
                    code = code * 16 + chars.next()?.to_digit(16)?;
                }
                out.push(char::from_u32(code)?);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// A scope no other recorder in this process shares.
fn fresh_scope() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("dpi-{}-{}-{}", std::process::id(), nanos, count)
}

/// The recorder's metric factories.
struct InMemoryMetrics(Weak<Shared>);

impl TelemetryMetrics for InMemoryMetrics {
    fn counter(&self, name: &str, options: InstrumentOptions) -> Rc<dyn TelemetryCounter> {
        Rc::new(self.recorder(MetricKind::Counter, name, options.into()))
    }

    fn up_down_counter(
        &self,
        name: &str,
        options: InstrumentOptions,
    ) -> Rc<dyn TelemetryUpDownCounter> {
        Rc::new(self.recorder(MetricKind::UpDownCounter, name, options.into()))
    }

    fn histogram(&self, name: &str, options: HistogramOptions) -> Rc<dyn TelemetryHistogram> {
        Rc::new(self.recorder(MetricKind::Histogram, name, options.into()))
    }
}

impl InMemoryMetrics {
    fn recorder(
        &self,
        kind: MetricKind,
        name: &str,
        options: CapturedOptions,
    ) -> MeasurementRecorder {
        // The capability outlives the recorder only if a caller keeps it after dropping the adapter;
        // a measurement then has nowhere to go, so the instrument records nothing.
        let shared = self.0.upgrade();
        MeasurementRecorder {
            shared,
            metadata: InstrumentMetadata {
                kind,
                name: name.to_string(),
                description: options.0.description,
                unit: options.0.unit,
                // Only a histogram keeps bucket hints. The original spreads them in only when the
                // instrument was created as one, so a counter's `boundaries` is never set.
                boundaries: if kind == MetricKind::Histogram {
                    options.0.boundaries
                } else {
                    None
                },
            },
        }
    }
}

/// The metadata an instrument captures at creation, so mutating the caller's options afterwards
/// cannot change what a later measurement records.
struct InstrumentMetadata {
    kind: MetricKind,
    name: String,
    description: Option<String>,
    unit: Option<String>,
    boundaries: Option<Vec<f64>>,
}

/// Options as a histogram's shape, which is the superset: a counter's carry no boundaries.
struct CapturedOptions(HistogramOptions);

impl From<InstrumentOptions> for CapturedOptions {
    fn from(options: InstrumentOptions) -> CapturedOptions {
        CapturedOptions(HistogramOptions {
            description: options.description,
            unit: options.unit,
            boundaries: None,
        })
    }
}

impl From<HistogramOptions> for CapturedOptions {
    fn from(options: HistogramOptions) -> CapturedOptions {
        CapturedOptions(options)
    }
}

/// Records one measurement of one instrument.
struct MeasurementRecorder {
    shared: Option<Rc<Shared>>,
    metadata: InstrumentMetadata,
}

impl MeasurementRecorder {
    fn record(
        &self,
        value: f64,
        attributes: SpanAttributes,
        exemplar: Option<&dyn TelemetryContext>,
    ) {
        let Some(shared) = &self.shared else {
            return;
        };
        let interval_ms = (shared.clock.wall_now() / INTERVAL_MS).floor() * INTERVAL_MS;
        let measurement = RecordedTelemetryMeasurement {
            kind: self.metadata.kind,
            name: self.metadata.name.clone(),
            description: self.metadata.description.clone(),
            unit: self.metadata.unit.clone(),
            boundaries: self.metadata.boundaries.clone(),
            value,
            attributes: attributes.detached(),
            context: exemplar.and_then(|span| span.carrier()),
        };
        shared
            .state
            .borrow_mut()
            .measurements
            .push(IntervalMeasurement {
                interval_ms,
                measurement,
            });
    }
}

impl TelemetryCounter for MeasurementRecorder {
    fn add(&self, value: f64, attributes: SpanAttributes) {
        self.record(value, attributes, None);
    }
}

impl TelemetryUpDownCounter for MeasurementRecorder {
    fn add(&self, value: f64, attributes: SpanAttributes) {
        self.record(value, attributes, None);
    }
}

impl TelemetryHistogram for MeasurementRecorder {
    fn record(
        &self,
        value: f64,
        attributes: SpanAttributes,
        exemplar: Option<&dyn TelemetryContext>,
    ) {
        MeasurementRecorder::record(self, value, attributes, exemplar);
    }
}

/// The recorder's carrier codec: a scope, a span id and a trace id.
struct InMemoryPropagation(Weak<Shared>);

impl TelemetryPropagation for InMemoryPropagation {
    fn inject(&self, context: &dyn TelemetryContext) -> Option<TelemetryCarrier> {
        context.carrier()
    }

    fn extract(&self, carrier: Option<&TelemetryCarrier>) -> ContextHandle {
        let Some(shared) = self.0.upgrade() else {
            // A capability that outlived its recorder extracts the shared inert context, which is
            // what a no-op codec does.
            return crate::noop::noop_context().context();
        };
        extract_context(&shared, carrier)
    }
}

/// A scalar attribute value for a query, for callers building one by hand.
impl From<&str> for ScalarValue {
    fn from(text: &str) -> ScalarValue {
        ScalarValue::String(text.to_string())
    }
}

/// A scalar attribute value for a query.
impl From<f64> for ScalarValue {
    fn from(value: f64) -> ScalarValue {
        ScalarValue::Number(value)
    }
}

/// A scalar attribute value for a query.
impl From<bool> for ScalarValue {
    fn from(value: bool) -> ScalarValue {
        ScalarValue::Bool(value)
    }
}
