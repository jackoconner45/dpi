// The shared inert context, instruments and codec used when an application provides no telemetry.
//
// The original freezes one instrument object per kind, one span object, and one metrics and one
// propagation object, and hands the same objects to every caller. Identity is observable there
// (`counter === other`), and the conformance suite checks it for the capability objects, so the port
// keeps one `Rc` per kind and clones it. The cells are `thread_local` because the values are `Rc`s
// and this crate is single-threaded (see `lib.rs`); a second thread would get its own copies, which
// nothing can observe, since no `Rc` crosses a thread boundary.

use std::rc::Rc;

use crate::attributes::SpanAttributes;
use crate::carrier::TelemetryCarrier;
use crate::context::{
    ContextHandle, SpanHandle, SpanLink, SpanOptions, TelemetryContext, TelemetrySpan,
};
use crate::metrics::{
    HistogramOptions, InstrumentOptions, TelemetryCounter, TelemetryHistogram, TelemetryMetrics,
    TelemetryUpDownCounter,
};
use crate::propagation::TelemetryPropagation;
use crate::status::SpanStatus;

thread_local! {
    static METRICS: Rc<dyn TelemetryMetrics> = Rc::new(NoopMetrics);
    static COUNTER: Rc<dyn TelemetryCounter> = Rc::new(NoopCounter);
    static UP_DOWN_COUNTER: Rc<dyn TelemetryUpDownCounter> = Rc::new(NoopCounter);
    static HISTOGRAM: Rc<dyn TelemetryHistogram> = Rc::new(NoopHistogram);
    static PROPAGATION: Rc<dyn TelemetryPropagation> = Rc::new(NoopPropagation);
    static CONTEXT: SpanHandle = SpanHandle::new(Rc::new(NoopSpan));
}

/// Shared instruments that never inspect or retain metadata, measurements or contexts.
pub fn noop_metrics() -> Rc<dyn TelemetryMetrics> {
    METRICS.with(Rc::clone)
}

/// Shared propagation capability that neither inspects nor retains its inputs.
///
/// Injection returns `None` and extraction returns the no-op context, whatever the carrier held.
pub fn noop_propagation() -> Rc<dyn TelemetryPropagation> {
    PROPAGATION.with(Rc::clone)
}

/// The shared telemetry context used when an application does not provide one.
///
/// Every span it hands out, nested or extracted, is the same inert handle: recording is a no-op,
/// links are dropped, and a child is its parent. That is the original's one shared frozen span,
/// including for nested spans.
pub fn noop_context() -> SpanHandle {
    CONTEXT.with(SpanHandle::clone)
}

struct NoopMetrics;

impl TelemetryMetrics for NoopMetrics {
    fn counter(&self, _name: &str, _options: InstrumentOptions) -> Rc<dyn TelemetryCounter> {
        COUNTER.with(Rc::clone)
    }

    fn up_down_counter(
        &self,
        _name: &str,
        _options: InstrumentOptions,
    ) -> Rc<dyn TelemetryUpDownCounter> {
        UP_DOWN_COUNTER.with(Rc::clone)
    }

    fn histogram(&self, _name: &str, _options: HistogramOptions) -> Rc<dyn TelemetryHistogram> {
        HISTOGRAM.with(Rc::clone)
    }
}

struct NoopCounter;

impl TelemetryCounter for NoopCounter {
    fn add(&self, _value: f64, _attributes: SpanAttributes) {}
}

impl TelemetryUpDownCounter for NoopCounter {
    fn add(&self, _value: f64, _attributes: SpanAttributes) {}
}

struct NoopHistogram;

impl TelemetryHistogram for NoopHistogram {
    fn record(
        &self,
        _value: f64,
        _attributes: SpanAttributes,
        _exemplar: Option<&dyn TelemetryContext>,
    ) {
    }
}

struct NoopPropagation;

impl TelemetryPropagation for NoopPropagation {
    fn inject(&self, _context: &dyn TelemetryContext) -> Option<TelemetryCarrier> {
        None
    }

    fn extract(&self, _carrier: Option<&TelemetryCarrier>) -> ContextHandle {
        noop_context().into_context()
    }
}

struct NoopSpan;

impl TelemetryContext for NoopSpan {
    fn start_span(&self, _options: SpanOptions) -> SpanHandle {
        noop_context()
    }

    fn metrics(&self) -> Option<Rc<dyn TelemetryMetrics>> {
        Some(noop_metrics())
    }

    fn propagation(&self) -> Option<Rc<dyn TelemetryPropagation>> {
        Some(noop_propagation())
    }
}

impl TelemetrySpan for NoopSpan {
    fn add_link(&self, _link: SpanLink) {}

    fn add_event(&self, _name: &str, _attributes: SpanAttributes) {}

    fn set_attributes(&self, _attributes: SpanAttributes) {}

    fn set_status(&self, _status: SpanStatus) {}

    fn end(&self) {}
}
