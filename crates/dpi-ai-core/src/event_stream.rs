// The generic event stream: a queue a producer pushes into and a consumer pulls from.
//
// `utils/event-stream.ts` defines `EventStream<T, R>`, which `packages/agent` uses for its own
// events (`EventStream<AgentEvent, AgentMessage[]>`), on top of the assistant-specific subclass in
// [`crate::stream`]. It is ported here because the agent crate cannot be written without it, and it
// belongs to this crate because the queue discipline is the same one [`crate::stream`] documents at
// length: the original's `FifoQueue` for events plus a `FifoQueue` of waiting resolvers.
//
// ## Why not `Stream` or a callback
//
// The reasoning on [`crate::stream`] applies unchanged: the original is push-based with an async
// iterator consumer, `futures::Stream` would need an executor the plan forbids, and a callback
// inverts control so the consumer cannot wait. So the stream is a queue: [`push`] never blocks,
// [`EventStream::next`] returns `None` once the producer finished and the queue is drained, and
// [`EventStream::result`] mirrors `result()`'s promise.
//
// ## The two behaviours worth pinning down
//
//   * `push` after the terminal event is ignored, which is the original's `if (this.done) return`.
//     The first event `is_complete` accepts ends the stream and becomes the result.
//   * `end(Some(result))` supplies a result even when no event carried one; a stream already ended
//     keeps the result it had.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// A queue a producer pushes into and a consumer pulls from, `EventStream<T, R>`.
///
/// `is_complete` decides which event ends the stream, and `extract_result` turns that event into the
/// result. Both are plain functions rather than trait objects, as in the original, because they are
/// chosen once at construction and never replaced.
#[derive(Clone, Debug)]
pub struct EventStream<T, R> {
    shared: Arc<StreamShared<T, R>>,
}

impl<T, R> EventStream<T, R>
where
    T: Clone,
    R: Clone,
{
    /// A stream and its producer handle.
    ///
    /// The producer half is a separate value ([`EventStreamSender`]) so the consumer can be shared
    /// and cloned the way a UI holds one handle while the loop holds another, without either being
    /// able to push.
    #[must_use]
    pub fn new(
        is_complete: fn(&T) -> bool,
        extract_result: fn(&T) -> R,
    ) -> (EventStreamSender<T, R>, Self) {
        let shared = Arc::new(StreamShared {
            state: Mutex::new(StreamState {
                events: VecDeque::new(),
                finished: false,
                result: None,
            }),
            is_complete,
            extract_result,
        });
        (
            EventStreamSender {
                shared: Arc::clone(&shared),
            },
            Self { shared },
        )
    }

    /// The next event, or `None` once the stream is finished and drained.
    ///
    /// This is the original's `[Symbol.asyncIterator]` body without the `await`: a caller that has
    /// pushed everything reads the same sequence a consumer would have awaited.
    pub fn next(&self) -> Option<T> {
        self.shared
            .state
            .lock()
            .expect("stream state is never poisoned")
            .events
            .pop_front()
    }

    /// The result, once one has been produced.
    ///
    /// `None` while the stream is in flight, and for a stream that ended without a result.
    #[must_use]
    pub fn result(&self) -> Option<R> {
        self.shared
            .state
            .lock()
            .expect("stream state is never poisoned")
            .result
            .clone()
    }

    /// Whether the stream saw its terminal event or was ended explicitly.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.shared
            .state
            .lock()
            .expect("stream state is never poisoned")
            .finished
    }
}

/// The producer half of an [`EventStream`].
#[derive(Clone, Debug)]
pub struct EventStreamSender<T, R> {
    shared: Arc<StreamShared<T, R>>,
}

impl<T, R> EventStreamSender<T, R>
where
    T: Clone,
    R: Clone,
{
    /// Queues an event, or ignores it once the stream is finished.
    ///
    /// An event `is_complete` accepts finishes the stream and becomes the result, so the guard is
    /// what makes a late push a no-op rather than a second terminal event.
    pub fn push(&self, event: T) {
        let mut state = self
            .shared
            .state
            .lock()
            .expect("stream state is never poisoned");
        if state.finished {
            return;
        }
        if (self.shared.is_complete)(&event) {
            state.result = Some((self.shared.extract_result)(&event));
            state.finished = true;
        }
        state.events.push_back(event);
    }

    /// Finishes the stream, optionally supplying the result.
    ///
    /// A stream already finished by a terminal event keeps that event's result; the original's
    /// `end()` resolves the promise only when nothing has resolved it yet.
    pub fn end(&self, result: Option<R>) {
        let mut state = self
            .shared
            .state
            .lock()
            .expect("stream state is never poisoned");
        state.finished = true;
        if let Some(result) = result {
            if state.result.is_none() {
                state.result = Some(result);
            }
        }
    }
}

#[derive(Debug)]
struct StreamShared<T, R> {
    state: Mutex<StreamState<T, R>>,
    is_complete: fn(&T) -> bool,
    extract_result: fn(&T) -> R,
}

#[derive(Debug)]
struct StreamState<T, R> {
    events: VecDeque<T>,
    finished: bool,
    result: Option<R>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    enum Event {
        Tick(u32),
        End(Vec<&'static str>),
    }

    fn is_complete(event: &Event) -> bool {
        matches!(event, Event::End(_))
    }

    fn extract_result(event: &Event) -> Vec<&'static str> {
        match event {
            Event::End(messages) => messages.clone(),
            Event::Tick(_) => Vec::new(),
        }
    }

    type Messages = Vec<&'static str>;

    fn stream() -> (
        EventStreamSender<Event, Messages>,
        EventStream<Event, Messages>,
    ) {
        EventStream::new(is_complete, extract_result)
    }

    #[test]
    fn events_come_out_in_push_order() {
        let (sender, stream) = stream();
        sender.push(Event::Tick(1));
        sender.push(Event::Tick(2));
        sender.end(None);
        assert_eq!(stream.next(), Some(Event::Tick(1)));
        assert_eq!(stream.next(), Some(Event::Tick(2)));
        assert_eq!(stream.next(), None);
    }

    #[test]
    fn the_terminal_event_becomes_the_result_and_later_pushes_are_dropped() {
        let (sender, stream) = stream();
        sender.push(Event::Tick(1));
        sender.push(Event::End(vec!["a"]));
        sender.push(Event::Tick(2));
        assert_eq!(stream.result(), Some(vec!["a"]));
        assert_eq!(stream.next(), Some(Event::Tick(1)));
        assert_eq!(stream.next(), Some(Event::End(vec!["a"])));
        assert_eq!(stream.next(), None);
    }

    #[test]
    fn end_supplies_the_result_when_no_event_did() {
        let (sender, stream) = stream();
        sender.push(Event::Tick(1));
        sender.end(Some(vec!["done"]));
        assert_eq!(stream.result(), Some(vec!["done"]));
    }

    #[test]
    fn a_late_end_does_not_replace_the_terminal_result() {
        let (sender, stream) = stream();
        sender.push(Event::End(vec!["first"]));
        sender.end(Some(vec!["second"]));
        assert_eq!(stream.result(), Some(vec!["first"]));
    }

    #[test]
    fn a_consumer_sees_the_result_before_draining() {
        let (sender, stream) = stream();
        sender.push(Event::End(vec!["x"]));
        // The result is not gated on draining: the agent loop reads it after its last event.
        assert_eq!(stream.result(), Some(vec!["x"]));
        assert!(stream.is_finished());
    }
}
