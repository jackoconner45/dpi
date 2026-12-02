// The adapter contract: starting spans, recording on them, and settling them.
//
// The original is a tree of interfaces with optional members: a `TelemetryContext` may expose
// `metrics` and `propagation`, `TelemetrySpan` extends a context with recording methods, and
// `startSpan(options, callback)` both creates the span and closes it. This module maps that onto two
// traits and two handles:
//
//   * [`TelemetryContext`] starts spans and exposes the adapter's optional capabilities. Object-safe,
//     so a caller holds a [`ContextHandle`] and an adapter implements the trait once.
//   * [`TelemetrySpan`] is a context that also records; `end` is the settlement the original keeps
//     private to `startSpan`.
//   * [`ContextHandle`] and [`SpanHandle`] are the shared, cloneable handles a caller passes around:
//     the original's `TelemetryContext` and `TelemetrySpan` objects. A handle is a context (it
//     starts children) and, for a span, a recorder.
//
// An adapter implements one trait, [`TelemetryContext`], plus [`TelemetrySpan`] for the span objects
// it returns, and builds handles with [`SpanHandle::new`]. That is deliberate: a backend has one way
// to open work (a root, a child, or a recovered remote parent), one way to attach data, and one way
// to close it - OpenTelemetry's `Tracer`/`Span`, Sentry's transaction, or a log line all fit that
// shape, and splitting the traits further would make every adapter write the same forwarding code
// twice.
//
// ## Deviations from the original
//
// * **No promises.** `startSpan` returns a promise and keeps the span open until the callback's
//   promise settles. This crate has no runtime (see `lib.rs`), so [`ContextHandle::span`] runs a
//   synchronous callback and settles on return, [`ContextHandle::span_result`] records an `Err` as
//   the error status, and [`ContextHandle::span_future`] returns a future that settles when the
//   inner future completes or is dropped.
// * **`end` is public.** The original has no `end()` because `startSpan` owns settlement; a
//   handle-based port needs one. [`ContextHandle::span`] is `startSpan(options, callback)`, and
//   `end` is what it calls. It is idempotent, and every recording call after it is inert.
// * **Automatic error status.** The original maps a throw or a rejection to `error` unless the
//   callback set a status. Rust has no thrown value at an adapter boundary, so the analogues are
//   covered: `span_result` records `Err`, and `end` records `error` while the thread unwinds (a
//   panic) unless a status was set.
// * **Capabilities are owned handles.** `metrics` and `propagation` return `Rc<dyn ...>` rather than
//   a borrowed reference: the original compares capability *identity* across a root, its children
//   and extracted parents, and an `Rc` clone of one object is the Rust way to keep that observable.
// * **`carrier` replaces the identity map.** The original keeps a module-level
//   `WeakMap<TelemetryContext, TelemetryCarrier>`, because a JavaScript object has nowhere to put
//   adapter metadata. Here the identity is an optional method on the context; an adapter that can
//   inject returns its carrier from it and needs no map.

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use crate::attributes::{AttributeValue, SpanAttributes};
use crate::carrier::TelemetryCarrier;
use crate::metrics::TelemetryMetrics;
use crate::propagation::TelemetryPropagation;
use crate::status::{SpanError, SpanStatus};

/// Where a span is linked from: a target context and optional link attributes.
///
/// The original's `SpanLink`. A link relates work without changing the child's parent, which is how
/// a retried request points at the attempt that triggered it.
#[derive(Clone, Debug)]
pub struct SpanLink {
    /// The target: a span, or a parent recovered by [`TelemetryPropagation::extract`].
    pub context: ContextHandle,
    /// Attributes describing why the link exists.
    pub attributes: SpanAttributes,
}

impl SpanLink {
    /// A link to `context` with no attributes.
    pub fn new(context: ContextHandle) -> SpanLink {
        SpanLink {
            context,
            attributes: SpanAttributes::new(),
        }
    }

    /// A link to `context` with attributes.
    pub fn with_attributes<I, K, V>(context: ContextHandle, attributes: I) -> SpanLink
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<AttributeValue>,
    {
        SpanLink {
            context,
            attributes: SpanAttributes::from_entries(attributes),
        }
    }
}

/// How to start a span: its name, start attributes, and initial links.
///
/// The original's `SpanOptions`. Attributes here are the ones a typed schema calls
/// `startAttributes`; a schema's `endAttributes` arrive through `set_attributes`.
#[derive(Clone, Debug, Default)]
pub struct SpanOptions {
    /// The span name, such as `dpi.ai.request`.
    pub name: String,
    /// Attributes known when the span starts.
    pub attributes: SpanAttributes,
    /// Links to other work, established at creation.
    pub links: Vec<SpanLink>,
}

impl SpanOptions {
    /// Options for a named span with no attributes or links.
    pub fn new(name: impl Into<String>) -> SpanOptions {
        SpanOptions {
            name: name.into(),
            attributes: SpanAttributes::new(),
            links: Vec::new(),
        }
    }

    /// Sets the start attributes.
    pub fn with_attributes(mut self, attributes: SpanAttributes) -> SpanOptions {
        self.attributes = attributes;
        self
    }

    /// Sets the initial links.
    pub fn with_links(mut self, links: Vec<SpanLink>) -> SpanOptions {
        self.links = links;
        self
    }

    /// Sets one start attribute.
    pub fn attribute(
        mut self,
        name: impl Into<String>,
        value: impl Into<AttributeValue>,
    ) -> SpanOptions {
        self.attributes.insert(name, value);
        self
    }
}

/// A context that starts spans, and the adapter's optional capabilities.
///
/// Implement this once per adapter. An adapter that returns `None` from both capability methods is
/// valid, which is the original's rule for an adapter that implements only `startSpan`.
pub trait TelemetryContext {
    /// Starts a span owned by this context and returns its handle.
    ///
    /// The span stays open until [`TelemetrySpan::end`]. Prefer [`ContextHandle::span`] or
    /// [`ContextHandle::span_result`], which run a callback and settle in one call - they are the
    /// original's `startSpan(options, callback)`.
    fn start_span(&self, options: SpanOptions) -> SpanHandle;

    /// The adapter-owned identity of this context, when it has one.
    ///
    /// `None` for a root, for a no-op context and for any context an adapter does not own: exactly
    /// the cases where the original's identity map has no entry and `inject` returns `undefined`.
    fn carrier(&self) -> Option<TelemetryCarrier> {
        None
    }

    /// The adapter's metric factories, when it has any.
    fn metrics(&self) -> Option<Rc<dyn TelemetryMetrics>> {
        None
    }

    /// The adapter's propagation codec, when it has one.
    fn propagation(&self) -> Option<Rc<dyn TelemetryPropagation>> {
        None
    }
}

/// A started span: a context that records, and settles once.
///
/// Every method is synchronous and, after [`TelemetrySpan::end`], inert - the original's rule for
/// calls made after settlement. Repeated `set_status` calls are last-write-wins, and
/// `set_attributes` merges with later values replacing earlier ones.
pub trait TelemetrySpan: TelemetryContext {
    /// Adds a link after the span started; ignored once the span has settled.
    fn add_link(&self, link: SpanLink);

    /// Records a named event with optional attributes, at the current time.
    fn add_event(&self, name: &str, attributes: SpanAttributes);

    /// Merges attributes into the span's bag.
    fn set_attributes(&self, attributes: SpanAttributes);

    /// Sets the final status; later calls replace earlier ones until the span ends.
    fn set_status(&self, status: SpanStatus);

    /// Records an automatic failure: the analogue of the original's throw-to-`error` mapping.
    ///
    /// The default records an error status, which is right for an adapter that cannot tell an
    /// automatic failure from an explicit one. An adapter that tracks whether `set_status` has run
    /// overrides it to keep an explicit status - the original's rule is that a throw after an
    /// explicit `set_status({status: "ok"})` leaves the status `ok`.
    fn record_failure(&self, error: SpanError) {
        self.set_status(SpanStatus::Error { error: Some(error) });
    }

    /// Settles the span.
    ///
    /// Idempotent. A span that ends while the thread is unwinding, and that never had an explicit
    /// status, records `error` with no detail, which is the original's behaviour for a throw that is
    /// not an `Error`.
    fn end(&self);
}

/// A shared handle to a context.
///
/// Cloning is reference counting, not a new context: the original hands the same object to a
/// callback and to every child it starts.
#[derive(Clone)]
pub struct ContextHandle {
    node: Rc<dyn TelemetryContext>,
}

impl ContextHandle {
    /// Wraps an adapter's context object.
    pub fn new(node: Rc<dyn TelemetryContext>) -> ContextHandle {
        ContextHandle { node }
    }

    /// The underlying context object.
    pub fn node(&self) -> &Rc<dyn TelemetryContext> {
        &self.node
    }

    /// Whether two handles refer to the same context object.
    pub fn same_context(&self, other: &ContextHandle) -> bool {
        Rc::ptr_eq(&self.node, &other.node)
    }

    /// Runs `callback` with a child span, settling it when the callback returns.
    ///
    /// This is the original's `startSpan(options, callback)`: the span is created, the callback runs
    /// once, synchronously, and the span ends as `ok` - or as `error` if the thread was unwinding.
    pub fn span<T>(&self, options: SpanOptions, callback: impl FnOnce(&SpanHandle) -> T) -> T {
        let child = self.start_span(options);
        let guard = SettleOnDrop::new(&child);
        let value = callback(&child);
        drop(guard);
        value
    }

    /// Runs `callback` with a child span, recording `Err` as an error status.
    ///
    /// The status carries the error's name and message, as the original's does for a thrown `Error`.
    /// An explicit `set_status` inside the callback still wins: this fills in only a status the
    /// callback left alone.
    pub fn span_result<T, E: SpanFailure>(
        &self,
        options: SpanOptions,
        callback: impl FnOnce(&SpanHandle) -> Result<T, E>,
    ) -> Result<T, E> {
        let child = self.start_span(options);
        let guard = SettleOnDrop::new(&child);
        let result = callback(&child);
        if let Err(error) = &result {
            child.node().record_failure(error.span_error());
        }
        drop(guard);
        result
    }

    /// Runs an async body with a child span, settling it when the future finishes or is dropped.
    ///
    /// The original keeps the span open until the callback's promise settles; this is that
    /// behaviour without a runtime. A future dropped before completion ends the span as `ok`: there
    /// is no value to judge, so a caller that needs `error` for a cancelled span sets it before
    /// dropping.
    pub fn span_future<T, Fut>(
        &self,
        options: SpanOptions,
        callback: impl FnOnce(SpanHandle) -> Fut,
    ) -> SpanFuture<T, Fut>
    where
        Fut: Future<Output = T>,
    {
        let child = self.start_span(options);
        let future = callback(child.clone());
        SpanFuture {
            child,
            future: Box::pin(future),
            settled: false,
        }
    }
}

impl TelemetryContext for ContextHandle {
    fn start_span(&self, options: SpanOptions) -> SpanHandle {
        self.node.start_span(options)
    }

    fn carrier(&self) -> Option<TelemetryCarrier> {
        self.node.carrier()
    }

    fn metrics(&self) -> Option<Rc<dyn TelemetryMetrics>> {
        self.node.metrics()
    }

    fn propagation(&self) -> Option<Rc<dyn TelemetryPropagation>> {
        self.node.propagation()
    }
}

impl std::fmt::Debug for ContextHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ContextHandle")
            .field("carrier", &self.carrier())
            .finish_non_exhaustive()
    }
}

/// A shared handle to a span.
///
/// Cloning is reference counting, not a new span: the original hands the same `TelemetrySpan` to a
/// callback and to every child it starts. The handle is both a context (children) and a span
/// (recording), like the original's `TelemetrySpan extends TelemetryContext`.
#[derive(Clone)]
pub struct SpanHandle {
    span: Rc<dyn TelemetrySpan>,
    // The same object as `span`, coerced once at construction. Building it here rather than on
    // demand keeps the crate on edition 2024's minimum toolchain without trait upcasting.
    context: Rc<dyn TelemetryContext>,
}

impl SpanHandle {
    /// Wraps an adapter's span. Adapters call this from [`TelemetryContext::start_span`].
    pub fn new<S: TelemetrySpan + 'static>(span: Rc<S>) -> SpanHandle {
        let context: Rc<dyn TelemetryContext> = span.clone();
        SpanHandle { span, context }
    }

    /// The underlying span object.
    pub fn node(&self) -> &Rc<dyn TelemetrySpan> {
        &self.span
    }

    /// This span as a context, which is what a [`SpanLink`] points at.
    pub fn context(&self) -> ContextHandle {
        ContextHandle::new(self.context.clone())
    }

    /// This span's carrier, which its adapter returns from [`TelemetryContext::carrier`].
    pub fn carrier(&self) -> Option<TelemetryCarrier> {
        self.context.carrier()
    }

    /// This span as a context handle, by value.
    pub fn into_context(self) -> ContextHandle {
        ContextHandle::new(self.context)
    }

    /// Whether two handles refer to the same span.
    pub fn same_span(&self, other: &SpanHandle) -> bool {
        Rc::ptr_eq(&self.span, &other.span)
    }

    /// Runs `callback` with a child span, settling it when the callback returns.
    ///
    /// The original's `startSpan(options, callback)` on a span.
    pub fn span<T>(&self, options: SpanOptions, callback: impl FnOnce(&SpanHandle) -> T) -> T {
        self.context().span(options, callback)
    }

    /// Runs `callback` with a child span, recording `Err` as an error status.
    pub fn span_result<T, E: SpanFailure>(
        &self,
        options: SpanOptions,
        callback: impl FnOnce(&SpanHandle) -> Result<T, E>,
    ) -> Result<T, E> {
        self.context().span_result(options, callback)
    }

    /// Runs an async body with a child span, settling it when the future finishes or is dropped.
    pub fn span_future<T, Fut>(
        &self,
        options: SpanOptions,
        callback: impl FnOnce(SpanHandle) -> Fut,
    ) -> SpanFuture<T, Fut>
    where
        Fut: Future<Output = T>,
    {
        self.context().span_future(options, callback)
    }
}

impl TelemetrySpan for SpanHandle {
    fn add_link(&self, link: SpanLink) {
        self.span.add_link(link);
    }

    fn add_event(&self, name: &str, attributes: SpanAttributes) {
        self.span.add_event(name, attributes);
    }

    fn set_attributes(&self, attributes: SpanAttributes) {
        self.span.set_attributes(attributes);
    }

    fn set_status(&self, status: SpanStatus) {
        self.span.set_status(status);
    }

    fn record_failure(&self, error: SpanError) {
        self.span.record_failure(error);
    }

    fn end(&self) {
        self.span.end();
    }
}

impl TelemetryContext for SpanHandle {
    fn start_span(&self, options: SpanOptions) -> SpanHandle {
        self.context.start_span(options)
    }

    fn carrier(&self) -> Option<TelemetryCarrier> {
        self.context.carrier()
    }

    fn metrics(&self) -> Option<Rc<dyn TelemetryMetrics>> {
        self.context.metrics()
    }

    fn propagation(&self) -> Option<Rc<dyn TelemetryPropagation>> {
        self.context.propagation()
    }
}

impl std::fmt::Debug for SpanHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SpanHandle")
            .field("carrier", &self.carrier())
            .finish_non_exhaustive()
    }
}

/// An error that can become a span status.
///
/// The blanket implementation covers every `std::error::Error`: the message comes from `Display` and
/// the name from the last segment of the type path (`TypeError` for
/// `my_crate::protocol::TypeError`), which is how a JavaScript `Error.name` reads. A type that is
/// not a `std::error::Error` implements this directly.
pub trait SpanFailure {
    /// The status detail for this failure.
    fn span_error(&self) -> SpanError;
}

impl<E: std::error::Error + ?Sized> SpanFailure for E {
    fn span_error(&self) -> SpanError {
        let full = std::any::type_name::<Self>();
        let name = full.rsplit("::").next().unwrap_or(full);
        SpanError {
            name: name.to_string(),
            message: self.to_string(),
        }
    }
}

/// Ends a span when it goes out of scope, so an early return or a panic still settles it.
struct SettleOnDrop<'a> {
    span: &'a SpanHandle,
}

impl<'a> SettleOnDrop<'a> {
    fn new(span: &'a SpanHandle) -> SettleOnDrop<'a> {
        SettleOnDrop { span }
    }
}

impl Drop for SettleOnDrop<'_> {
    fn drop(&mut self) {
        self.span.end();
    }
}

/// The future returned by [`ContextHandle::span_future`].
///
/// Settlement happens in `Drop`, which is where the original's promise settling lands: every way out
/// of the future - completion, cancellation, a panic while polling - ends the span exactly once.
pub struct SpanFuture<T, Fut: Future<Output = T>> {
    child: SpanHandle,
    future: Pin<Box<Fut>>,
    settled: bool,
}

impl<T, Fut: Future<Output = T>> Future for SpanFuture<T, Fut> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<T> {
        let this = self.get_mut();
        // The inner future lives in a `Pin<Box<_>>` that is never moved, so `as_mut` is the whole
        // projection this needs; the outer type is `Unpin` because both fields are.
        let polled = this.future.as_mut().poll(context);
        if polled.is_ready() {
            this.settled = true;
            this.child.end();
        }
        polled
    }
}

impl<T, Fut: Future<Output = T>> Drop for SpanFuture<T, Fut> {
    fn drop(&mut self) {
        if !self.settled {
            self.child.end();
        }
    }
}
