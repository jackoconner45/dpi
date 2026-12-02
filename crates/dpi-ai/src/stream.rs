// Awaiting events on a `dpi_ai_core::AssistantMessageEventStream`.
//
// `dpi_ai_core`'s stream is a queue with a producer: `next()` pops the front event and returns `None`
// when the queue is momentarily empty, and `is_finished()` says whether a terminal event has been
// pushed. That is the right shape for a consumer that pushes everything first, and it is wrong for a
// consumer that reads while the producer is still working, because an empty queue looks exactly like
// a finished stream.
//
// This module supplies the missing half: [`next_event`] yields the next event, yielding the scheduler
// while the producer has not produced one, and returns `None` only once the stream is finished and
// drained. Nothing is buffered: each event is handed over as soon as it is pushed, which is the
// original's `for await (const event of stream)`.
//
// The core stream is left alone: `packages/agent` and any host that drives a producer synchronously
// depend on its current behaviour.

use std::time::Duration;

use dpi_ai_core::{AssistantMessageEvent, AssistantMessageEventStream};

/// How long to wait before checking a stream that has produced nothing, in milliseconds.
///
/// A producer runs on its own task, so a single `yield_now` is normally enough for it to run. The
/// sleep is the fallback for the case where it is not: it costs one timer tick, and only when the
/// producer has gone a whole iteration without producing anything.
const IDLE_WAIT_MS: u64 = 1;

/// The next event, awaiting the producer.
///
/// `None` once the stream is finished and drained, which happens after the terminal `done`/`error`
/// event has been read or after an explicit `end`.
pub async fn next_event(stream: &AssistantMessageEventStream) -> Option<AssistantMessageEvent> {
    let mut idle = false;
    loop {
        // Always read first: a speculative `next()` to test for emptiness would discard the event it
        // popped.
        if let Some(event) = stream.next() {
            return Some(event);
        }
        if stream.is_finished() {
            return None;
        }
        if idle {
            tokio::time::sleep(Duration::from_millis(IDLE_WAIT_MS)).await;
        } else {
            tokio::task::yield_now().await;
        }
        idle = true;
    }
}

/// Every remaining event, collected. For a test or a caller that wants the whole sequence.
pub async fn collect_events(stream: &AssistantMessageEventStream) -> Vec<AssistantMessageEvent> {
    let mut events = Vec::new();
    while let Some(event) = next_event(stream).await {
        events.push(event);
    }
    events
}

/// Waits until the producer has finished, for a caller that only wants the result.
pub async fn wait_finished(stream: &AssistantMessageEventStream) {
    while !stream.is_finished() {
        tokio::task::yield_now().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::stream::StreamTiming;
    use dpi_ai_core::{Api, AssistantMessage, Extra, JsNumber, ProviderId, StopReason};

    fn message(stop_reason: StopReason) -> AssistantMessage {
        let mut message = AssistantMessage::pending(
            Api::from("pi-messages"),
            ProviderId::from("radius"),
            "auto",
            JsNumber::new(1.0),
        );
        message.stop_reason = stop_reason;
        message
    }

    #[tokio::test]
    async fn events_are_read_while_the_producer_is_still_working() {
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        let producer = tokio::spawn(async move {
            sender.push(AssistantMessageEvent::Start {
                partial: message(StopReason::Pending),
                extra: Extra::new(),
            });
            // A gap between pushes: the consumer must not treat the empty queue as the end.
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            sender.push(AssistantMessageEvent::Done {
                reason: dpi_ai_core::DoneReason::Stop,
                message: message(StopReason::Stop),
                extra: Extra::new(),
            });
        });
        let events = collect_events(&stream).await;
        producer.await.expect("the producer finishes");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].type_name(), "start");
        assert_eq!(events[1].type_name(), "done");
        assert!(stream.result().is_some());
    }

    #[tokio::test]
    async fn no_event_is_lost_through_the_idle_path() {
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        let producer = tokio::spawn(async move {
            for index in 0..5 {
                sender.push(AssistantMessageEvent::TextDelta {
                    content_index: JsNumber::from(0i64),
                    delta: index.to_string(),
                    partial: message(StopReason::Pending),
                    extra: Extra::new(),
                });
                tokio::task::yield_now().await;
            }
            sender.push(AssistantMessageEvent::Done {
                reason: dpi_ai_core::DoneReason::Stop,
                message: message(StopReason::Stop),
                extra: Extra::new(),
            });
        });
        let events = collect_events(&stream).await;
        producer.await.expect("the producer finishes");
        let deltas: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AssistantMessageEvent::TextDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, vec!["0", "1", "2", "3", "4"]);
        assert_eq!(events.len(), 6);
    }

    #[tokio::test]
    async fn an_empty_finished_stream_yields_nothing() {
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        sender.end(None);
        assert!(collect_events(&stream).await.is_empty());
    }
}
