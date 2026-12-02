// The "the caller cancelled this run" flag.
//
// The original threads an `AbortSignal` through every hook, every stream function and every tool.
// `dpi-ai-core` exposes the same thing as [`dpi_ai_core::CancelToken`], a shared one-way flag, and this
// is a second handle on it so a caller's `abort()` and the loop's checks read and write the same
// bit: [`CancelToken::from_shared`] wraps the loop's token in a `CancelToken` a tool can hold.
//
// Re-exported rather than wrapped so a tool, a hook and a stream function all take one type.

pub use dpi_ai_core::CancelToken;

/// A signal that is never cancelled, for a call made outside a run.
///
/// The original's `RunToolCallOptions.signal` is optional and an absent one means "nothing will
/// cancel this"; this is that, as a value rather than an `Option` at every check.
#[must_use]
pub fn never() -> CancelToken {
    CancelToken::new()
}
