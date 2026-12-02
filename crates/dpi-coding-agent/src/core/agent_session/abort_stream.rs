// Cancelling the request in flight.
//
// The original passes an `AbortSignal` through the request options, so `session.abort()` reaches the
// provider's chunk loop and the response stops at the next chunk. In this port the agent loop's
// cancellation token stops *between* requests, not inside one: `StreamFn` takes the model, the
// transcript and the options, and the options carry no signal, so the transport has no token to poll.
//
// Rather than widen `StreamFn` (and every provider behind it), the session wraps the caller's
// transport in [`AbortableStream`]: each request installs a fresh token in a slot the session owns,
// and the wrapper forwards the provider's events through a stream of its own. `abort()` cancels the
// token; the forwarder then ends the stream with the aborted message built from the last partial it
// forwarded, so the loop sees a real `error`/`aborted` terminal event and the transcript keeps
// exactly the text that had arrived.
//
// What this does not do is interrupt the provider's own HTTP read: the producer task finishes its
// response into a stream nobody reads. That is invisible to the session and the transcript, and it is
// the smallest change that makes Escape reach a live request.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai_core::message::AssistantMessage;
use dpi_ai_core::stream::{AssistantMessageEventStream, ErrorReason};
use dpi_ai_core::{
    AssistantMessageEvent, CancelToken, Extra, JsNumber, Model, ProviderId, SimpleStreamOptions,
    StopReason, TranscriptContext,
};

use dpi_agent::{Clock, StreamFn};

/// The token of the request in flight, shared between the session and the wrapper.
///
/// `None` between requests. A token is one-way, so every request gets its own; `abort` takes the
/// current one and cancels it.
pub type InFlight = Arc<Mutex<Option<CancelToken>>>;

/// A stream function whose current request can be cancelled.
///
/// The session builds one around the transport its host supplied, so `abort()` has a token that the
/// request in flight is actually watching.
pub struct AbortableStream {
    inner: Arc<dyn StreamFn>,
    in_flight: InFlight,
    clock: Arc<dyn Clock>,
}

impl AbortableStream {
    /// Wraps `inner`, recording each request's token in `in_flight`.
    #[must_use]
    pub fn new(inner: Arc<dyn StreamFn>, in_flight: InFlight, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner,
            in_flight,
            clock,
        }
    }
}

#[async_trait]
impl StreamFn for AbortableStream {
    async fn stream(
        &self,
        model: &Model,
        context: TranscriptContext,
        options: SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        let source = self.inner.stream(model, context, options).await;
        let token = CancelToken::new();
        *self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(token.clone());
        let (sender, target) = AssistantMessageEventStream::host_clock();
        let now: JsNumber = self.clock.now_epoch_ms();
        let model = model.clone();
        tokio::spawn(async move {
            let mut partial: Option<AssistantMessage> = None;
            loop {
                if token.is_cancelled() {
                    // The response stops here. The terminal message is what had arrived, marked the
                    // way the provider marks a cancelled request.
                    let mut message = partial.unwrap_or_else(|| {
                        AssistantMessage::pending(
                            model.api.clone(),
                            ProviderId::from(model.provider.as_str().to_string()),
                            model.id.clone(),
                            now,
                        )
                    });
                    message.stop_reason = StopReason::Aborted;
                    message.error_message = Some("Request aborted".to_owned());
                    sender.push(AssistantMessageEvent::Error {
                        reason: ErrorReason::Aborted,
                        error: message,
                        extra: Extra::new(),
                    });
                    return;
                }
                match source.next() {
                    Some(event) => {
                        if let Some(seen) = event.partial() {
                            partial = Some(seen.clone());
                        }
                        let terminal = event.is_terminal();
                        sender.push(event);
                        if terminal {
                            sender.end(None);
                            return;
                        }
                    }
                    None => {
                        if source.is_finished() {
                            sender.end(None);
                            return;
                        }
                        tokio::task::yield_now().await;
                    }
                }
            }
        });
        target
    }
}

impl std::fmt::Debug for AbortableStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AbortableStream")
            .field(
                "in_flight",
                &self.in_flight.lock().map(|slot| slot.is_some()),
            )
            .finish_non_exhaustive()
    }
}
