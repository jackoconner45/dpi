// The in-memory adapter's normalized snapshots of what it recorded.

use crate::attributes::SpanAttributes;
use crate::carrier::TelemetryCarrier;
use crate::metrics::MetricKind;
use crate::status::SpanStatus;

/// A recorded event, normalized: no timestamp, because `get_spans` snapshots carry none.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordedTelemetryEvent {
    /// The event name.
    pub name: String,
    /// The event's attributes.
    pub attributes: SpanAttributes,
}

/// A recorded link: the target's carrier rather than a span handle.
///
/// A snapshot must outlive the recorder's spans, so a link stores the identity it would inject, not
/// the target object.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordedTelemetryLink {
    /// The target span's carrier.
    pub context: TelemetryCarrier,
    /// Why the link exists.
    pub attributes: SpanAttributes,
}

/// A recorded span, in span-start order, as `get_spans` returns it.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordedTelemetrySpan {
    /// A deterministic numeric id, unique within one recorder.
    pub id: u64,
    /// The local parent's id, or `None` for a root and for a parent owned by another recorder.
    pub parent_id: Option<u64>,
    /// The carrier this span injects.
    pub context: TelemetryCarrier,
    /// The parent's carrier, when the span had a parent; `None` for a root.
    ///
    /// A remote parent has `parent_id: None` but a `parent_context`: that is what tells a reader the
    /// span was continued from another process rather than started here.
    pub parent_context: Option<TelemetryCarrier>,
    /// Links, in the order they were added.
    pub links: Vec<RecordedTelemetryLink>,
    /// The span name.
    pub name: String,
    /// The merged attributes.
    pub attributes: SpanAttributes,
    /// Events, in the order they were recorded.
    pub events: Vec<RecordedTelemetryEvent>,
    /// The final status.
    pub status: SpanStatus,
    /// Whether the span has ended.
    pub settled: bool,
    /// The order spans ended in, from 1; `None` while the span is open.
    ///
    /// A counter rather than a timestamp so a parent always sorts after its children regardless of
    /// clock resolution.
    pub end_sequence: Option<u64>,
}

/// One recorded measurement, without its private interval timestamp.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordedTelemetryMeasurement {
    /// The instrument kind.
    pub kind: MetricKind,
    /// The instrument name.
    pub name: String,
    /// The description the instrument was created with.
    pub description: Option<String>,
    /// The unit the instrument declared.
    pub unit: Option<String>,
    /// The histogram's bucket hints, when it declared any.
    pub boundaries: Option<Vec<f64>>,
    /// The recorded value.
    pub value: f64,
    /// The measurement's attributes.
    pub attributes: SpanAttributes,
    /// The exemplar span's carrier, when the measurement was correlated with one.
    pub context: Option<TelemetryCarrier>,
}
