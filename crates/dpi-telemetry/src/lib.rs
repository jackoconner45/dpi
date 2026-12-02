//! A vendor-neutral telemetry contract, ported from `@earendil-works/pi-telemetry`.
//!
//! The package defines what an adapter must do, offers a shared do-nothing implementation and one
//! reference adapter that records in memory, and defines the vocabulary a package's domain schema
//! declares. It deliberately owns no exporter, no global current span and no backend: a host holds
//! one adapter and passes a span down the call tree explicitly.
//!
//! ## Why one trait per adapter, and handles for callers
//!
//! [`TelemetryContext`] is the only trait an adapter must implement; [`TelemetrySpan`] is what the
//! span objects it returns implement. A backend has one way to open work, one way to attach data and
//! one way to close it - OpenTelemetry's `Tracer`/`Span`, a Sentry transaction, or a log record all
//! fit that shape - so splitting it further would make every adapter write the same forwarding code
//! twice. Callers hold [`ContextHandle`] and [`SpanHandle`], which are `Rc` handles to those objects:
//! the original passes the same JavaScript object around, and a handle is how Rust shares one object
//! by identity.
//!
//! ## Threading
//!
//! Everything here is single-threaded, like the rest of this workspace: `dpi-tui`'s `TuiBase`, its
//! overlay stack and its component tree are `Rc<RefCell<..>>`, and a telemetry span is passed down a
//! call tree on one task. The shared recording state is an `Rc<RefCell<MemoryState>>` too. `Arc` and
//! a lock would buy nothing: the capabilities are `Rc<dyn ..>`, the callbacks are `FnOnce` and the
//! futures need no `Send`, so a `Send` handle would still not be usable from another thread. A caller
//! that needs telemetry on another thread sends its carrier (a plain string map) and extracts it
//! there.
//!
//! ## No runtime, so no promises
//!
//! The original's `startSpan` returns a promise and settles the span when the callback's promise
//! settles. This crate has no async runtime and no dependency on one: [`ContextHandle::span`] runs a
//! synchronous callback, [`ContextHandle::span_result`] maps `Err` to an `error` status, and
//! [`ContextHandle::span_future`] returns a plain future that settles on completion or drop. The span
//! is opened by `telemetry_start`'s other halves in the same way the original opens it synchronously
//! before returning the promise.
//!
//! ## Deviations from the original, in one list
//!
//! * `startSpan(options, callback)` becomes `span` / `span_result` / `span_future` plus a public
//!   `end`, because a handle-based port needs settlement the promise used to imply. See
//!   `context.rs`.
//! * Schema checking is runtime, not compile-time: `as const` inference has no Rust equivalent, so
//!   `schema.rs` validates and `typed.rs` returns [`schema::SchemaViolation`]. A call that the
//!   original rejected at compile time leaves no recording here.
//! * The in-memory recorder's scope is `dpi-<pid>-<nanos>-<counter>` instead of
//!   `crypto.randomUUID()` (no `std` equivalent), and the clock is injected rather than read from
//!   globals. See `memory.rs` and `clock.rs`.
//! * Stores are synchronous. `TelemetryStore` in the original returns promises; a store here returns
//!   values, and an adapter over a network backend returns futures from its own API rather than
//!   implement this trait. See `store.rs`.
//! * `SpanStatus`'s error detail is `Option<SpanError>` rather than `error?: {name, message}`, and a
//!   panic in a callback records a bare `error` status because Rust has no thrown value to copy.
//! * `TelemetryMetrics`'s factories take `InstrumentOptions` / `HistogramOptions` by value instead of
//!   an optional object; `InstrumentOptions::default()` is the original's no-options call.
//!
//! ## What this crate does not port
//!
//! The `testing` subpath (`createTelemetryAdapterConformance`, whose cases assert through
//! `node:assert` and `AsyncDisposable` fixtures) has no Rust analogue that would not be a second test
//! framework inside a library. Its cases live in `tests/conformance.rs` instead, where they run
//! against this crate's adapters and a test adapter written in the test file.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// The attribute bag and its six value kinds.
pub mod attributes;
/// The opaque cross-process carrier.
pub mod carrier;
/// The anchored monotonic-and-wall clock span times come from.
pub mod clock;
/// The adapter contract: contexts, spans and handles.
pub mod context;
/// The JavaScript semantics the report and the times depend on.
pub mod js;
/// The in-memory reference adapter.
pub mod memory;
/// Metric instruments and their schema definitions.
pub mod metrics;
/// The shared inert context, instruments and codec.
pub mod noop;
/// The optional propagation codec.
pub mod propagation;
/// The in-memory adapter's normalized snapshots.
pub mod recorded;
/// The text report of stored spans.
pub mod render;
/// Serializable schema values and their validation.
pub mod schema;
/// A span's final status.
pub mod status;
/// Settled telemetry as a store reads it, and the queries for it.
pub mod store;
/// Schema-bound span and metric helpers.
pub mod typed;

// The contract
//
// `index.ts` re-exports the attribute types, the carrier and the context interfaces first, then the
// metrics contract, then the no-op values and the schema inference types.
pub use attributes::{AttributeValue, ScalarValue, SpanAttributes};
pub use carrier::TelemetryCarrier;
pub use context::{
    ContextHandle, SpanFailure, SpanFuture, SpanHandle, SpanLink, SpanOptions, TelemetryContext,
    TelemetrySpan,
};
pub use propagation::TelemetryPropagation;

// Metrics
//
// The original's schema inference types (`InferStartAttributes`, `ExactTelemetryAttributes`,
// `SchemaTelemetrySpan`, ...) have no Rust form: they narrow a literal type. `typed.rs` carries the
// runtime equivalents, and `SchemaViolation` is what replaces their compile errors.
pub use metrics::{
    HistogramOptions, InstrumentOptions, MetricDefinition, MetricKind, TelemetryCounter,
    TelemetryHistogram, TelemetryMetrics, TelemetryUpDownCounter, histogram_definition,
};

// No-op context
pub use noop::{noop_context, noop_metrics, noop_propagation};

// In-memory reference adapter
pub use clock::{
    AnchoredClock, ClockSource, FixedClock, FixedClockReading, SystemClock, default_clock,
    microseconds, telemetry_now,
};
pub use memory::InMemoryTelemetryContext;
pub use recorded::{
    RecordedTelemetryEvent, RecordedTelemetryLink, RecordedTelemetryMeasurement,
    RecordedTelemetrySpan,
};

// Stored telemetry
pub use store::{
    MetricQuery, StoredMetric, StoredSpan, StoredSpanEvent, StoredSpanLink, StoredTrace,
    TelemetryStore, TracePage, TraceQuery,
};

// Rendering
pub use render::render_trace;

// Schema
pub use schema::{
    Cardinality, RequiredAttributeDefinition, SchemaViolation, TelemetryAttributeDefinition,
    TelemetryAttributeType, TelemetryEventDefinition, TelemetryMetricAttributeDefinition,
    TelemetryParentDefinition, TelemetrySchema, TelemetrySpanDefinition,
};
pub use typed::{TypedCounter, TypedHistogram, TypedMetrics, TypedSpanStarter};

/// Status of a span, re-exported at the root like the original's `SpanStatus`.
pub use status::{SpanError, SpanStatus};
