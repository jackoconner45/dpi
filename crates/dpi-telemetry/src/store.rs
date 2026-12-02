// Settled telemetry as a store reads it: stored spans and traces, metric rows, and the queries for
// them.

use crate::attributes::{ScalarValue, SpanAttributes};
use crate::status::SpanStatus;

/// A settled span snapshot, independent of the recording adapter.
///
/// Times are milliseconds at microsecond resolution; event times are relative to the span's start.
/// A store returns only settled spans, which is why `ended_ms` is not an `Option`.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredSpan {
    /// The span's globally unique id, `<recorder scope>:<counter>` for the in-memory adapter.
    pub id: String,
    /// The trace it belongs to.
    pub trace_id: String,
    /// The parent's id, when the parent is stored in the same place.
    pub parent_id: Option<String>,
    /// The span name.
    pub name: String,
    /// Wall-clock milliseconds since the epoch, from the adapter's clock.
    pub started_ms: f64,
    /// Wall-clock milliseconds since the epoch, from the adapter's clock.
    pub ended_ms: f64,
    /// The span's final attributes.
    pub attributes: SpanAttributes,
    /// Events, in the order they were recorded.
    pub events: Vec<StoredSpanEvent>,
    /// Links, in the order they were added.
    pub links: Vec<StoredSpanLink>,
    /// The span's final status.
    pub status: SpanStatus,
}

/// An event on a stored span.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredSpanEvent {
    /// The event name.
    pub name: String,
    /// Milliseconds since the span started, to the microsecond.
    pub time_ms: f64,
    /// The event's attributes.
    pub attributes: SpanAttributes,
}

/// A link from a stored span to work in another trace.
///
/// Both ids are carried, because the target may live in a different store: a link never implies the
/// target is reachable here.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredSpanLink {
    /// The target's trace id.
    pub trace_id: String,
    /// The target's span id.
    pub span_id: String,
    /// Why the link exists.
    pub attributes: SpanAttributes,
}

/// A trace as a store returns it: its id and the spans stored locally.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredTrace {
    /// The trace id, which is the root span's id for a trace this store recorded from the root.
    pub trace_id: String,
    /// The spans stored locally, in span-start order.
    pub spans: Vec<StoredSpan>,
}

/// One metric interval row: the aggregation a store keeps for a series.
///
/// The in-memory adapter maps each raw measurement to a count-one row, so `count` is 1 and `sum`,
/// `min` and `max` are all the measurement there; a backend with real aggregation fills them in.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredMetric {
    /// The interval's start, in milliseconds since the epoch.
    pub interval_ms: f64,
    /// The instrument name.
    pub name: String,
    /// The instrument kind.
    pub kind: crate::metrics::MetricKind,
    /// The unit, when the instrument declared one.
    pub unit: Option<String>,
    /// The attributes of the measurements in this row.
    pub attributes: SpanAttributes,
    /// How many measurements the row covers.
    pub count: f64,
    /// Their sum.
    pub sum: f64,
    /// The smallest measurement.
    pub min: f64,
    /// The largest measurement.
    pub max: f64,
}

/// A page of traces plus the cursor that continues it.
#[derive(Clone, Debug, PartialEq)]
pub struct TracePage {
    /// The traces, newest trace start first.
    pub traces: Vec<StoredTrace>,
    /// An opaque continuation to pass back with the same filters, present only when more traces
    /// remain.
    pub cursor: Option<String>,
}

/// Filters for [`TelemetryStore::find_traces`].
///
/// Every field is optional, and the original's `undefined` is `None` here. Two filters have a
/// meaning that is easy to miss: `name` matches the trace's *earliest stored span*, not any span,
/// and every entry of `attributes` must match *one* span, which may be anywhere in the trace.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TraceQuery {
    /// Name of the earliest stored span. Span id breaks start-time ties.
    pub name: Option<String>,
    /// All equalities must match one span; that span may be anywhere in the trace.
    pub attributes: Vec<(String, ScalarValue)>,
    /// Keep only traces with at least one error status.
    pub errors: bool,
    /// Inclusive lower bound on the earliest stored span's start time.
    pub start_min: Option<f64>,
    /// Inclusive upper bound on the earliest stored span's start time.
    pub start_max: Option<f64>,
    /// Positive page size; the store defaults to 20 when absent.
    pub limit: Option<usize>,
    /// Opaque continuation from the previous page; retain the same filters.
    pub cursor: Option<String>,
}

/// Filters for [`TelemetryStore::find_metrics`].
#[derive(Clone, Debug, PartialEq)]
pub struct MetricQuery {
    /// The instrument name to read.
    pub name: String,
    /// Inclusive lower bound on interval start time.
    pub start_min: Option<f64>,
    /// Inclusive upper bound on interval start time.
    pub start_max: Option<f64>,
    /// Attributes every returned row's measurements must carry.
    pub attributes: Vec<(String, ScalarValue)>,
}

impl MetricQuery {
    /// A query for one instrument, unbounded and unfiltered.
    pub fn named(name: impl Into<String>) -> MetricQuery {
        MetricQuery {
            name: name.into(),
            start_min: None,
            start_max: None,
            attributes: Vec::new(),
        }
    }

    /// Restricts the query to an inclusive interval start range.
    pub fn within(mut self, start_min: Option<f64>, start_max: Option<f64>) -> MetricQuery {
        self.start_min = start_min;
        self.start_max = start_max;
        self
    }

    /// Requires these attributes on every returned row.
    pub fn with_attributes(
        mut self,
        attributes: impl IntoIterator<Item = (String, ScalarValue)>,
    ) -> MetricQuery {
        self.attributes = attributes.into_iter().collect();
        self
    }
}

/// Read settled traces without depending on a storage backend.
///
/// The original returns promises; there is no runtime here, so the methods are synchronous. An
/// adapter over a network store would return a future of its own rather than implement this trait -
/// see the deviation note in `lib.rs`.
pub trait TelemetryStore {
    /// Finds traces matching a query, newest trace start first.
    fn find_traces(&self, query: TraceQuery) -> TracePage;

    /// Returns one trace, when this store has any of its spans.
    fn get_trace(&self, trace_id: &str) -> Option<StoredTrace>;

    /// Reads metric interval rows matching a query.
    fn find_metrics(&self, query: MetricQuery) -> Vec<StoredMetric>;
}
