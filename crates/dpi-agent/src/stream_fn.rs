// The hook that injects the LLM transport, and the caller-owned slot that stands in for the
// original's process-wide default.
//
// # Why a trait, and not a stored closure
//
// The original's `StreamFn` is a function value; a Rust caller could pass `Arc<dyn Fn>` instead, and
// that was the alternative. The trait is chosen because `stream` has to be `async` and
// dyn-dispatched at the same time: a `Fn` returning a boxed future forces every caller to write the
// `Box::pin` and every signature to spell out `Pin<Box<dyn Future>>`. A trait method with
// `#[async_trait]` is the same object with the boxing moved into the implementation, and it leaves
// room for a transport that carries state (a connection pool, a retry policy) without being wrapped
// in a closure first. [`stream_fn`] adapts a plain async closure for the common case, so a test is
// as short as the original's.
//
// # The global, and what replaces it
//
// `stream-fn.ts` keeps `let defaultStreamFn` at module scope with `setDefaultStreamFn` /
// `getDefaultStreamFn` around it. That is a process-wide mutable global: two agents in one process
// cannot install different defaults, and a test cannot run in parallel with another that sets one.
// `docs/PLAN.md` rules out hidden process state for the same reason.
//
// So the default is a value the caller owns: [`StreamFnSlot`]. It is `Clone` and internally shared,
// so one slot can be handed to every loop and every `Agent` that should fall back to the same
// transport - the original's arrangement, made explicit. A caller that genuinely wants one
// process-wide default builds a single slot in its own `static`/`OnceLock` and passes it: the global
// then belongs to the application instead of to this library.
//
// The slot keeps the original's failure. [`StreamFnSlot::get`] reports
// [`AgentError::NoDefaultStreamFn`] when nothing is installed, and the loop consults the slot only
// when the caller omitted the transport, so an explicit `stream_fn` never reads it.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai_core::{
    AssistantMessageEventStream, Model, SimpleStreamOptions, StreamTiming, TranscriptContext,
};

use crate::error::AgentError;

/// The LLM transport the loop calls once per provider request.
///
/// Contract, from the original's doc comment:
///
/// - `stream` must not fail: request, model and runtime failures are encoded in the returned stream
///   as protocol events ending in an `error` [`AssistantMessage`](dpi_ai_core::AssistantMessage) whose
///   `stop_reason` is `error` or `aborted` and whose `error_message` says why.
/// - The context is *normalised*: the prompt and tool declarations are carried by the transcript's
///   system messages, never by `system_prompt`/`tools`.
#[async_trait]
pub trait StreamFn: Send + Sync {
    /// Streams one assistant response.
    async fn stream(
        &self,
        model: &Model,
        context: TranscriptContext,
        options: SimpleStreamOptions,
    ) -> AssistantMessageEventStream;
}

/// A [`StreamFn`] from an async closure, the form a test or a small transport uses.
struct ClosureStreamFn<F> {
    function: F,
}

#[async_trait]
impl<F, Fut> StreamFn for ClosureStreamFn<F>
where
    F: Fn(&Model, TranscriptContext, SimpleStreamOptions) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = AssistantMessageEventStream> + Send,
{
    async fn stream(
        &self,
        model: &Model,
        context: TranscriptContext,
        options: SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        (self.function)(model, context, options).await
    }
}

/// Adapts an async closure to a [`StreamFn`].
pub fn stream_fn<F, Fut>(function: F) -> Arc<dyn StreamFn>
where
    F: Fn(&Model, TranscriptContext, SimpleStreamOptions) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = AssistantMessageEventStream> + Send + 'static,
{
    Arc::new(ClosureStreamFn { function })
}

/// A caller-owned slot holding the fallback transport, the port of `defaultStreamFn`.
///
/// Clone it to share one default between several loops or agents: every clone reads and writes the
/// same slot.
#[derive(Clone, Default)]
pub struct StreamFnSlot {
    inner: Arc<Mutex<Option<Arc<dyn StreamFn>>>>,
}

impl StreamFnSlot {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A slot already holding `function`.
    #[must_use]
    pub fn installed(function: Arc<dyn StreamFn>) -> Self {
        let slot = Self::new();
        slot.set(Some(function));
        slot
    }

    /// Installs `function`, or clears the slot with `None` - the original's
    /// `setDefaultStreamFn(undefined)`.
    pub fn set(&self, function: Option<Arc<dyn StreamFn>>) {
        *self
            .inner
            .lock()
            .expect("the default stream function slot is never poisoned") = function;
    }

    /// The installed transport, or [`AgentError::NoDefaultStreamFn`].
    pub fn get(&self) -> Result<Arc<dyn StreamFn>, AgentError> {
        self.inner
            .lock()
            .expect("the default stream function slot is never poisoned")
            .clone()
            .ok_or(AgentError::NoDefaultStreamFn)
    }

    /// Whether a transport is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .lock()
            .expect("the default stream function slot is never poisoned")
            .is_some()
    }
}

impl std::fmt::Debug for StreamFnSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StreamFnSlot")
            .field("installed", &self.is_installed())
            .finish()
    }
}

/// The host clock a transport's streams are created with.
///
/// The original's streams always use the host clock; a test that wants deterministic `durationMs`
/// passes [`StreamTiming::frozen`] to [`AssistantMessageEventStream::new`] instead.
#[must_use]
pub fn host_timing() -> StreamTiming {
    StreamTiming::host()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    use crate::test_support::model;

    #[test]
    fn an_empty_slot_reports_the_originals_error() {
        let slot = StreamFnSlot::new();
        assert!(!slot.is_installed());
        let error = match slot.get() {
            Ok(_) => panic!("an empty slot has no transport"),
            Err(error) => error,
        };
        assert_eq!(error, AgentError::NoDefaultStreamFn);
        assert_eq!(
            error.to_string(),
            "No default stream function configured. Pass streamFn explicitly or call setDefaultStreamFn()."
        );
    }

    #[tokio::test]
    async fn a_closure_adapter_calls_through() {
        let function = stream_fn(|model: &Model, _context, _options| {
            let message = crate::test_support::assistant_text("hi", &model.api, &model.provider);
            ready({
                let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
                sender.end(Some(message));
                stream
            })
        });
        let slot = StreamFnSlot::installed(function);
        assert!(slot.is_installed());
        let installed = slot.get().expect("a transport");
        let stream = installed
            .stream(
                &model(),
                TranscriptContext::empty(),
                SimpleStreamOptions::default(),
            )
            .await;
        assert_eq!(
            stream.result().map(|message| message.stop_reason),
            Some(dpi_ai_core::StopReason::Stop)
        );
    }

    #[test]
    fn clearing_the_slot_restores_the_error() {
        let slot = StreamFnSlot::installed(stream_fn(|_, _, _| {
            ready(AssistantMessageEventStream::new(StreamTiming::frozen()).1)
        }));
        assert!(slot.is_installed());
        slot.set(None);
        assert!(!slot.is_installed());
    }
}
