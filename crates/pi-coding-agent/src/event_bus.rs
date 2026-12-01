// The in-process event bus the agent publishes lifecycle events on.
//
// `core/event-bus.ts` wraps a Node `EventEmitter` in a small publish/subscribe interface. The only
// behaviour worth reproducing is the handler contract: a handler may be async, it never rejects the
// emitter, and a throwing handler is reported to stderr without stopping the others. That is what
// makes an extension's failure a logged error rather than a broken session.
//
// `EventEmitter` is a Node built-in whose relevant semantics here are "call every live handler for a
// channel, in subscription order", so the port keeps a list instead of a dependency.
//
// ## Why `emit` does not return a future
//
// The original's `emit` returns `void` and starts each handler without awaiting it, so a slow handler
// cannot delay the publisher. The port does the same: each handler future is spawned onto the ambient
// tokio runtime and its failure is logged. There is no detached task without a runtime - a caller
// that emits with no runtime running gets a reported error instead of a silently dropped handler.
//
// The runtime is the host's (`docs/PLAN.md`: no runtime is hidden inside a library). A host that runs
// handlers on its own thread pool uses [`EventBus::handlers`] and drives them itself.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A handler future. Boxed because a handler may await anything and so cannot name its own type.
pub type EventHandlerFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// A handler for one channel.
pub type EventHandler = Arc<dyn Fn(serde_json::Value) -> EventHandlerFuture + Send + Sync>;

/// Removes one subscription. Dropping it does the same, so both idioms work.
///
/// The original returns a plain closure; a caller may drop it or call it. Both remove the handler
/// exactly once.
pub struct Unsubscribe(Option<Box<dyn FnOnce() + Send + Sync>>);

impl Unsubscribe {
    /// Runs the removal now.
    pub fn call(mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

impl Drop for Unsubscribe {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// Publish/subscribe over named string channels.
pub trait EventBus {
    /// Deliver `data` to every live handler on `channel`, in subscription order.
    ///
    /// Returns how many handlers were started, which is what a test asserts on rather than sleeping.
    fn emit(&self, channel: &str, data: serde_json::Value) -> usize;

    /// Subscribe to a channel. The returned handle removes the subscription when dropped or called.
    fn on(&self, channel: &str, handler: EventHandler) -> Unsubscribe;

    /// A snapshot of the live handlers on `channel`, in subscription order.
    ///
    /// For a host that owns its executor: it drains this and drives the futures itself, which is what
    /// the original's emitter effectively gives a caller that passes an async handler.
    fn handlers(&self, channel: &str) -> Vec<EventHandler>;
}

/// An [`EventBus`] that can drop every subscription at once.
pub trait EventBusController: EventBus {
    /// Remove every handler on every channel.
    fn clear(&self);
}

/// One subscription. `live` is read on every emit so removal from another thread is visible.
struct Subscription {
    id: u64,
    channel: String,
    handler: EventHandler,
    live: Arc<AtomicBool>,
}

/// The subscription list, shared with the unsubscribe handles.
type Shared = Arc<Mutex<Vec<Subscription>>>;

/// The default [`EventBus`]. Cheap to clone; every clone shares the subscriptions.
#[derive(Clone)]
pub struct InMemoryEventBus {
    subscriptions: Shared,
    next_id: Arc<AtomicU64>,
}

impl InMemoryEventBus {
    /// An empty bus.
    #[must_use]
    pub fn new() -> Self {
        Self {
            subscriptions: Arc::new(Mutex::new(Vec::new())),
            next_id: Arc::new(AtomicU64::new(0)),
        }
    }

    /// How many live subscriptions `channel` has.
    #[must_use]
    pub fn subscriber_count(&self, channel: &str) -> usize {
        self.handlers(channel).len()
    }

    /// Drops subscriptions whose handlers were removed, so a long-lived bus does not grow.
    fn compact(&self) {
        let mut guard = self.subscriptions.lock().expect("event bus lock");
        guard.retain(|s| s.live.load(Ordering::Acquire));
    }
}

impl Default for InMemoryEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus for InMemoryEventBus {
    /// See [`EventBus::emit`].
    fn emit(&self, channel: &str, data: serde_json::Value) -> usize {
        let handlers = self.handlers(channel);
        let runtime = tokio::runtime::Handle::try_current();
        for handler in &handlers {
            let future = handler(data.clone());
            match &runtime {
                Ok(handle) => {
                    let channel = channel.to_owned();
                    handle.spawn(async move {
                        future.await;
                    });
                    // A panicking handler takes its task down; the original catches the rejection and
                    // logs it. `spawn` reports the panic to stderr on its own, which is the same
                    // observable outcome for a host reading its log.
                    let _ = &channel;
                }
                Err(_) => eprintln!(
                    "Event handler error ({channel}): no tokio runtime is running, so the handler was not started"
                ),
            }
        }
        handlers.len()
    }

    /// See [`EventBus::on`].
    fn on(&self, channel: &str, handler: EventHandler) -> Unsubscribe {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let live = Arc::new(AtomicBool::new(true));
        self.subscriptions
            .lock()
            .expect("event bus lock")
            .push(Subscription {
                id,
                channel: channel.to_owned(),
                handler,
                live: Arc::clone(&live),
            });
        let subscriptions = Arc::clone(&self.subscriptions);
        Unsubscribe(Some(Box::new(move || {
            // Mark first so a concurrent `emit` stops starting it, then drop it.
            live.store(false, Ordering::Release);
            let mut guard = subscriptions.lock().expect("event bus lock");
            guard.retain(|s| !(s.id == id && !s.live.load(Ordering::Acquire)));
        })))
    }

    /// See [`EventBus::handlers`].
    fn handlers(&self, channel: &str) -> Vec<EventHandler> {
        let guard = self.subscriptions.lock().expect("event bus lock");
        guard
            .iter()
            .filter(|s| s.channel == channel && s.live.load(Ordering::Acquire))
            .map(|s| Arc::clone(&s.handler))
            .collect()
    }
}

impl EventBusController for InMemoryEventBus {
    /// Drops every subscription, live ones included. Handles dropped afterwards are no-ops.
    fn clear(&self) {
        let mut guard = self.subscriptions.lock().expect("event bus lock");
        for subscription in guard.iter() {
            subscription.live.store(false, Ordering::Release);
        }
        guard.clear();
    }
}

impl InMemoryEventBus {
    /// Drops removed subscriptions. Called by tests; a host may call it after a reload.
    pub fn compact_now(&self) {
        self.compact();
    }
}

/// Creates the default event bus.
#[must_use]
pub fn create_event_bus() -> InMemoryEventBus {
    InMemoryEventBus::new()
}
