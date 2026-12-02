// The optional propagation codec an adapter may expose: carrier in, context out.

use crate::carrier::TelemetryCarrier;
use crate::context::ContextHandle;

/// Optional transport capability implemented by an application's telemetry adapter.
///
/// A carrier is the only thing a transport sends; a context or span never leaves the process. The
/// two methods are synchronous, and their contract is the original's: `inject` returns `None` for a
/// root, a no-op context, or any context the adapter does not own; `extract` returns a
/// receiver-owned parent whose carrier survives a JSON round trip, and falls back to the adapter's
/// root for an absent or unrecognized carrier.
pub trait TelemetryPropagation {
    /// Returns a detached carrier for a known span or extracted parent, including a settled one.
    ///
    /// Takes any context rather than a span, because a parent recovered by [`Self::extract`] must be
    /// injectable again: that is what a second hop of the same trace does.
    fn inject(&self, context: &dyn crate::context::TelemetryContext) -> Option<TelemetryCarrier>;

    /// Returns a receiver-owned parent context, or the adapter's root when the carrier is absent or
    /// unrecognized.
    ///
    /// Extraction checks only that the required carrier keys hold strings; identifiers are opaque
    /// and get no format validation.
    fn extract(&self, carrier: Option<&TelemetryCarrier>) -> ContextHandle;
}
