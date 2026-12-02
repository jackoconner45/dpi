// The event sink: how the loop hands an event to its consumer.
//
// `AgentEventSink = (event: AgentEvent) => Promise<void> | void` in the original. The loop awaits every
// emit, which is what makes a slow subscriber stall the loop and a subscriber's own awaits part of a
// run's settlement.
//
// A Rust sink has two jobs that cannot be one closure:
//
//   * the loop must `await` delivery, so a consumer can be async;
//   * a tool's `onUpdate` callback is synchronous - the original's returns `void` and queues its
//     promise - so a partial result has to be recorded without awaiting.
//
// So the sink is a queue plus a delivery function. [`EventSink::push_now`] appends without awaiting (a
// tool's update); [`EventSink::send`] appends and then drains, awaiting delivery in order. Because a
// tool's end event is emitted after `execute` returns, a queued update is always drained before its own
// end - which is the order the original's `await Promise.all(updateEvents)` produces.
//
// The lifetime is the sink's consumer: an [`crate::Agent`] delivers into its own state through a
// closure that borrows `&self`, while a run owned by a caller's task delivers with a `'static`
// closure. One type covers both because the closure's lifetime is the parameter.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::event::AgentEvent;

/// The future a delivery function returns.
pub type EventFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

/// Where a run's events go.
pub struct EventSink<'a> {
    pending: Arc<Mutex<VecDeque<AgentEvent>>>,
    deliver: Arc<dyn Fn(AgentEvent) -> EventFuture<'a> + Send + Sync + 'a>,
}

impl<'a> EventSink<'a> {
    /// A sink that delivers each event with `deliver`.
    pub fn new<F>(deliver: F) -> Self
    where
        F: Fn(AgentEvent) -> EventFuture<'a> + Send + Sync + 'a,
    {
        Self {
            pending: Arc::new(Mutex::new(VecDeque::new())),
            deliver: Arc::new(deliver),
        }
    }

    /// A sink from a synchronous consumer, the shape of the original's
    /// `(event) => stream.push(event)`.
    pub fn from_fn<F>(deliver: F) -> Self
    where
        F: Fn(AgentEvent) + Send + Sync + 'a,
    {
        Self::new(move |event| {
            deliver(event);
            Box::pin(std::future::ready(()))
        })
    }

    /// A sink that appends to a shared list, and the list. A test's sink.
    #[must_use]
    pub fn collector() -> (Self, Arc<Mutex<Vec<AgentEvent>>>) {
        let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_events = Arc::clone(&events);
        let sink = Self::from_fn(move |event| {
            sink_events
                .lock()
                .expect("the collector is never poisoned")
                .push(event);
        });
        (sink, events)
    }

    /// Queues an event without awaiting delivery.
    ///
    /// A tool's `onUpdate` uses this; the loop drains it before the call's end event.
    pub fn push_now(&self, event: AgentEvent) {
        self.pending
            .lock()
            .expect("the event queue is never poisoned")
            .push_back(event);
    }

    /// Queues an event and delivers everything queued, in order.
    pub async fn send(&self, event: AgentEvent) {
        self.push_now(event);
        self.drain().await;
    }

    /// Delivers every queued event, in order.
    pub async fn drain(&self) {
        loop {
            let next = self
                .pending
                .lock()
                .expect("the event queue is never poisoned")
                .pop_front();
            match next {
                Some(event) => (self.deliver)(event).await,
                None => break,
            }
        }
    }

    /// A handle that can queue events without borrowing the sink.
    ///
    /// A tool's update callback needs one, because `AgentTool::execute` outlives the borrow the loop
    /// has on its sink. The queue is shared, so the loop drains the handle's events in order.
    #[must_use]
    pub fn handle(&self) -> EventSender {
        EventSender {
            pending: Arc::clone(&self.pending),
        }
    }
}

impl Clone for EventSink<'_> {
    fn clone(&self) -> Self {
        Self {
            pending: Arc::clone(&self.pending),
            deliver: Arc::clone(&self.deliver),
        }
    }
}

impl std::fmt::Debug for EventSink<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pending = self
            .pending
            .lock()
            .expect("the event queue is never poisoned")
            .len();
        formatter
            .debug_struct("EventSink")
            .field("pending", &pending)
            .finish()
    }
}

/// A send-only handle on a sink's queue, for a closure that outlives the sink borrow.
#[derive(Clone, Debug)]
pub struct EventSender {
    pending: Arc<Mutex<VecDeque<AgentEvent>>>,
}

impl EventSender {
    /// Queues an event; the owning sink delivers it on its next drain.
    pub fn push(&self, event: AgentEvent) {
        self.pending
            .lock()
            .expect("the event queue is never poisoned")
            .push_back(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn events_arrive_in_the_order_they_were_sent_and_queued() {
        let (sink, events) = EventSink::collector();
        sink.send(AgentEvent::AgentStart).await;
        sink.push_now(AgentEvent::TurnStart);
        sink.send(AgentEvent::TurnEnd {
            message: crate::message::AgentMessage::user_text("x", dpi_ai_core::JsNumber::new(0.0)),
            tool_results: Vec::new(),
        })
        .await;
        let types: Vec<&str> = events
            .lock()
            .unwrap()
            .iter()
            .map(AgentEvent::type_name)
            .collect();
        // `turn_start` was queued before `turn_end` was sent, so it is delivered first.
        assert_eq!(types, vec!["agent_start", "turn_start", "turn_end"]);
    }

    #[tokio::test]
    async fn a_handle_queues_into_the_owning_sink() {
        let (sink, events) = EventSink::collector();
        let handle = sink.handle();
        handle.push(AgentEvent::TurnStart);
        sink.send(AgentEvent::AgentStart).await;
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .map(AgentEvent::type_name)
                .collect::<Vec<_>>(),
            vec!["turn_start", "agent_start"]
        );
    }
}
