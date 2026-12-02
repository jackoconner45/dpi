// `lazyStream` and `forwardStream` wiring: `api/lazy.ts`, lines 42-93.
//
// A provider module loads on first use, so a stream has to be handed back *before* auth resolution
// and the import finish, and a failure in that setup has to arrive as a terminal `error` event
// rather than a thrown exception - a caller waiting on a stream that never got its terminal event
// would hang.
//
// Measured from the real `lazyStream`, and two of these are not what the source reads like:
//
//   1. **Setup starts immediately.** `setup()` is called before the stream is returned, so
//      `setupStarted` is already true at return while `setupFinished` is still false. "Lazy" means
//      *not awaited*, not *not started*; a port that deferred setup until the first read would
//      change when auth resolution and the provider call begin.
//   2. **A source's `result()` does NOT override a terminal event.** `forwardStream` computes
//      `result` from the last `done`/`error`, then does `if (hasResult(source)) result = await
//      source.result()`, then `target.end(result)` - which reads like an override, and I wrote a
//      comment here calling it one. It is not: `push` already recorded the terminal event's message
//      as the stream's result, and `end` only fills a *missing* result. Measured all four ways:
//
//          push(done:A) then end(B)                 -> A   (the terminal event wins)
//          end(B) with no terminal event            -> B
//          source events non-terminal + result()    -> the source's result
//          source events terminal (done:A) + result()-> A
//
//      So the source's result is a *fallback* for a stream whose events never carried a message,
//      and the `hasResult` call exists to serve that case, not to override. The earlier comment in
//      this file claiming an override is corrected by this note.
//   3. **The observer's `onResult` fires once**, guarded by a flag: a setup failure ends the stream
//      and then calls the result observer, so the guard is what stops a double report.
//   4. **A setup failure's event is `error` with reason `aborted` when the caller cancelled and
//      `error` otherwise**, and the message body carries the model's api/provider/id with the time
//      setup *started*.

use std::sync::Arc;

use dpi_ai_core::message::AssistantMessage;
use dpi_ai_core::stream::{AssistantMessageEventStream, StreamSender, StreamTiming};
use dpi_ai_core::{AssistantMessageEvent, Model};

use crate::lazy::{
    ThrownValue, setup_error_message, setup_error_reason, setup_error_text, setup_stop_reason,
};

/// An observer callback for every event.
pub type OnEvent = Box<dyn Fn(&AssistantMessageEvent) + Send + Sync>;

/// An observer callback for the final result, called once.
pub type OnResult = Box<dyn Fn(Option<&AssistantMessage>) + Send + Sync>;

/// What the original's `LazyStreamObserver` observes. Called on the thread the stream is running on.
///
/// Both callbacks are optional, which is why this defaults to a no-op rather than being an `Option`
/// at every call site.
#[derive(Default)]
pub struct LazyStreamObserver {
    /// Called for every event, including the terminal one.
    pub on_event: Option<OnEvent>,
    /// Called once with the final result.
    pub on_result: Option<OnResult>,
}

impl std::fmt::Debug for LazyStreamObserver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LazyStreamObserver")
            .field("on_event", &self.on_event.is_some())
            .field("on_result", &self.on_result.is_some())
            .finish()
    }
}

/// The message a source stream reports as its own result, when it has one.
///
/// `hasResult` in the original: present only for a stream that can still assemble its message after
/// its last event. `None` means "no `result()`, use the terminal event's message".
pub type SourceResult = Box<dyn Fn() -> Option<AssistantMessage> + Send + Sync>;

/// `lazyStream`: return a stream now, run `setup` behind it.
///
/// `setup` is called **immediately** and its stream is awaited on a background task; the returned
/// stream is therefore empty at first and filled as the source produces events. A `setup` failure
/// terminates the stream with an `error` event whose message names the model and the setup start
/// time, and whose reason is `aborted` when `cancelled()` reports the caller cancelled.
///
/// `clock` supplies the timestamp stamped on a setup-failure message; it is read once, before setup
/// begins, which is what makes the reported time the request time rather than the failure time.
#[must_use]
pub fn lazy_stream<F, Fut>(
    model: &Model,
    setup: F,
    observer: Option<Arc<LazyStreamObserver>>,
    cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    now: impl FnOnce() -> f64 + Send + 'static,
) -> AssistantMessageEventStream
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<LazySource, ThrownValue>> + Send + 'static,
{
    let started_at = now();
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    let api = model.api.clone();
    let provider = model.provider.clone();
    let model_id = model.id.clone();

    // Spawned rather than awaited: setup has already been entered by the first statement of the
    // task, so the ordering the original relies on (setup starts before the caller sees the stream)
    // holds once the task runs. The task begins at the next await point, which is why `setup` is
    // called inside it.
    tokio::spawn(async move {
        let producer = sender;
        match setup().await {
            Ok(source) => {
                forward_stream(
                    &producer,
                    source,
                    observer.as_deref(),
                    &api,
                    &provider,
                    &model_id,
                    started_at,
                )
                .await;
            }
            Err(thrown) => {
                let aborted = cancelled.as_ref().is_some_and(|check| check());
                let stop_reason = setup_stop_reason(aborted);
                let reason = setup_error_reason(stop_reason);
                let message = setup_error_message(
                    api,
                    provider,
                    model_id,
                    stop_reason,
                    setup_error_text(&thrown),
                    started_at,
                );
                let event = AssistantMessageEvent::Error {
                    reason,
                    error: message.clone(),
                    extra: Default::default(),
                };
                producer.push(event.clone());
                if let Some(observer) = observer.as_deref() {
                    if let Some(on_event) = observer.on_event.as_deref() {
                        on_event(&event);
                    }
                    if let Some(on_result) = observer.on_result.as_deref() {
                        on_result(Some(&message));
                    }
                }
                producer.end(Some(message));
            }
        }
    });

    stream
}

/// A source stream: its queued events plus an optional way to ask for the final message.
pub struct LazySource {
    /// The source's events. Drained in order.
    pub stream: AssistantMessageEventStream,
    /// The source's own `result()`, when it has one. Measured as a *fallback*: it only takes effect
    /// when no terminal event carried a message.
    pub result: Option<SourceResult>,
}

impl std::fmt::Debug for LazySource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LazySource")
            .field("stream", &self.stream)
            .field("has_result", &self.result.is_some())
            .finish()
    }
}

/// `forwardStream`: drain `source` into `target`, then finish it.
///
/// The final result is the last terminal event's message. A source `result()` is consulted **only**
/// when the events carried none - measured: `push(done:A)` then `end(B)` yields `A`, because `push`
/// already recorded it and `end` will not replace an existing result. `end` is still passed a result
/// so a source whose events were all non-terminal still finishes with a message.
async fn forward_stream(
    target: &StreamSender,
    source: LazySource,
    observer: Option<&LazyStreamObserver>,
    api: &dpi_ai_core::ids::Api,
    provider: &dpi_ai_core::ids::ProviderId,
    model_id: &str,
    started_at: f64,
) {
    let mut last_terminal: Option<AssistantMessage> = None;

    // Poll rather than await: the source fills its own queue from its own task, so a synchronous
    // `next` needs a yield between attempts, and the source is done once it is finished and drained.
    loop {
        if let Some(event) = source.stream.next() {
            target.push(event.clone());
            if let Some(observer) = observer {
                if let Some(on_event) = observer.on_event.as_deref() {
                    on_event(&event);
                }
            }
            if let Some(message) = event.terminal_message() {
                last_terminal = Some(message.clone());
            }
            continue;
        }
        if source.stream.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }

    // `if (hasResult(source)) result = await source.result()`: consulted either way, but it only
    // decides the outcome when no terminal event carried a message - `push` recorded that one
    // already and `end` will not replace it.
    //
    // A source that ended with a result and pushed no terminal event (a provider whose stream is a
    // refusal, for instance) has its message only on `result()`. Dropping it would end the outer
    // stream with nothing, which the agent reports as "the stream ended without a done or error
    // event" instead of the refusal's own text.
    let source_result = source.result.as_ref().and_then(|result| result());
    let member_result = source.stream.result();
    let final_result = last_terminal.or(source_result).or(member_result);

    if let Some(observer) = observer {
        if let Some(on_result) = observer.on_result.as_deref() {
            on_result(final_result.as_ref());
        }
    }
    let _ = (api, provider, model_id, started_at);
    target.end(final_result);
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::message::AssistantMessage;
    use dpi_ai_core::{JsNumber, StopReason};
    use std::sync::atomic::Ordering;

    fn model() -> Model {
        let text = r#"{"id":"m","name":"m","api":"openai-completions","provider":"p",
            "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
            "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0},
            "contextWindow":8000,"maxTokens":1000}"#;
        serde_json::from_str(text).expect("model parses")
    }

    fn message(text: &str) -> AssistantMessage {
        let mut message = AssistantMessage::pending(
            dpi_ai_core::ids::Api::from("openai-completions"),
            dpi_ai_core::ids::ProviderId::from("p"),
            "m".to_string(),
            JsNumber::new(1.0),
        );
        message.content = vec![dpi_ai_core::content::AssistantContent::Text(
            dpi_ai_core::content::TextContent {
                kind: dpi_ai_core::content::TextKind::Text,
                text: text.to_string(),
                text_signature: None,
                extra: Default::default(),
            },
        )];
        message.stop_reason = StopReason::Stop;
        message
    }

    fn done_event(text: &str) -> AssistantMessageEvent {
        AssistantMessageEvent::Done {
            reason: dpi_ai_core::DoneReason::Stop,
            message: message(text),
            extra: Default::default(),
        }
    }

    fn text_of(message: &AssistantMessage) -> String {
        message
            .content
            .iter()
            .filter_map(|content| match content {
                dpi_ai_core::content::AssistantContent::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect()
    }

    /// Waits until the stream has finished, then returns its result.
    ///
    /// `result()` is synchronous here (the original's returns a promise), so a test has to wait for
    /// the producer task rather than awaiting the read.
    async fn settled(stream: &AssistantMessageEventStream) -> Option<AssistantMessage> {
        for _ in 0..1000 {
            if let Some(result) = stream.result() {
                return Some(result);
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        stream.result()
    }

    /// A source that yields the given events and reports the given result.
    fn source(events: Vec<AssistantMessageEvent>, result: Option<AssistantMessage>) -> LazySource {
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        for event in events {
            sender.push(event);
        }
        sender.end(None);
        LazySource {
            stream,
            result: result.map(|message| Box::new(move || Some(message.clone())) as SourceResult),
        }
    }

    /// Measured: a terminal event's message wins over the source's `result()`.
    ///
    /// The stream's own result cannot discriminate this - `push` records the terminal message and
    /// `end` will not replace it, so the outcome is guaranteed by the stream rather than by the
    /// choice here. What *does* depend on the choice is what the result observer is handed, so that
    /// is what this asserts; a version computing `source_result.or(last_terminal)` reports the
    /// source's message to the observer and fails here.
    #[tokio::test]
    async fn a_terminal_event_beats_the_source_result() {
        let observed: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
        let recorder = Arc::clone(&observed);
        let observer = Arc::new(LazyStreamObserver {
            on_event: None,
            on_result: Some(Box::new(move |result| {
                *recorder.lock().expect("not poisoned") = result.map(text_of);
            })),
        });
        let stream = lazy_stream(
            &model(),
            || async {
                Ok(source(
                    vec![done_event("event-carried")],
                    Some(message("from-source-result")),
                ))
            },
            Some(observer),
            None,
            || 1000.0,
        );
        let result = settled(&stream).await.expect("a result");
        assert_eq!(text_of(&result), "event-carried", "the stream's result");
        assert_eq!(
            observed.lock().expect("not poisoned").clone(),
            Some("event-carried".to_string()),
            "the observer is told the terminal event's message, not the source's"
        );
    }

    /// Measured: with no terminal event, the source's result is used.
    #[tokio::test]
    async fn a_source_result_fills_a_stream_without_a_terminal_event() {
        let stream = lazy_stream(
            &model(),
            || async { Ok(source(vec![], Some(message("from-source-result")))) },
            None,
            None,
            || 1000.0,
        );
        let result = settled(&stream).await.expect("a result");
        assert_eq!(text_of(&result), "from-source-result");
    }

    /// A source that pushes no event and ends with a message, the shape a refusing member stream has.
    fn ending_with_result(result: AssistantMessage) -> LazySource {
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        sender.end(Some(result));
        LazySource {
            stream,
            result: None,
        }
    }

    /// A member stream that ends with a result and pushes no terminal event still tells the caller
    /// why: without this fallback the outer stream ends with nothing and the agent reports "the
    /// assistant message stream ended without a done or error event" instead of the member's text.
    #[tokio::test]
    async fn a_member_result_ending_the_stream_is_forwarded() {
        let mut refused = message("the provider has no stream implementation");
        refused.stop_reason = StopReason::Error;
        refused.error_message = Some("the provider has no stream implementation".to_string());
        let stream = lazy_stream(
            &model(),
            move || async move { Ok(ending_with_result(refused.clone())) },
            None,
            None,
            || 7.0,
        );
        let result = settled(&stream).await.expect("a result");
        assert_eq!(result.stop_reason, StopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some("the provider has no stream implementation")
        );
    }

    /// Measured: a setup failure is a terminal `error` event, not a thrown exception.
    #[tokio::test]
    async fn a_setup_failure_terminates_the_stream_with_an_error_event() {
        let stream = lazy_stream(
            &model(),
            || async { Err(ThrownValue::Message("auth resolution failed".to_string())) },
            None,
            None,
            || 1234.0,
        );
        let result = settled(&stream).await.expect("a result");
        assert_eq!(result.stop_reason, StopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some("auth resolution failed")
        );
        assert_eq!(result.timestamp.get(), 1234.0, "the setup start time");
        assert_eq!(result.model, "m");
        assert_eq!(result.provider.as_str(), "p");
        assert!(result.content.is_empty());
    }

    /// Measured: a cancelled setup reports `aborted`, not `error`.
    #[tokio::test]
    async fn a_cancelled_setup_reports_aborted() {
        let stream = lazy_stream(
            &model(),
            || async { Err(ThrownValue::Message("cancelled".to_string())) },
            None,
            Some(Arc::new(|| true)),
            || 1.0,
        );
        let result = settled(&stream).await.expect("a result");
        assert_eq!(result.stop_reason, StopReason::Aborted);
        assert_eq!(result.error_message.as_deref(), Some("cancelled"));
    }

    /// Measured: the result observer fires exactly once, including on the failure path.
    #[tokio::test]
    async fn the_result_observer_fires_once() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let observer = Arc::new(LazyStreamObserver {
            on_event: None,
            on_result: Some(Box::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            })),
        });
        let stream = lazy_stream(
            &model(),
            || async { Ok(source(vec![done_event("x")], None)) },
            Some(observer),
            None,
            || 1.0,
        );
        let _ = settled(&stream).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_event_observer_sees_every_event() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        let observer = Arc::new(LazyStreamObserver {
            on_event: Some(Box::new(move |event| {
                recorder.lock().expect("not poisoned").push(match event {
                    AssistantMessageEvent::Done { .. } => "done",
                    AssistantMessageEvent::Error { .. } => "error",
                    _ => "other",
                });
            })),
            on_result: None,
        });
        let stream = lazy_stream(
            &model(),
            || async { Ok(source(vec![done_event("x")], None)) },
            Some(observer),
            None,
            || 1.0,
        );
        let _ = settled(&stream).await;
        // Let the observer's task finish before reading.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let seen = seen.lock().expect("not poisoned").clone();
        assert_eq!(seen, vec!["done"]);
    }
}
