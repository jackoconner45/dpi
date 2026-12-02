// An in-memory transport pair, for client and adapter tests, from `transports/in-memory.ts`.
//
// Delivery is deferred to a later turn rather than run inline, because a server answering inside
// `send` would otherwise answer before the client had recorded its pending request, and the reply
// would be reported as one for an unknown id. The original defers with `queueMicrotask`, which is
// also FIFO: two sends in a row arrive in the order they were made. A per-transport queue drained by
// one task gives both properties; `tokio::spawn` per message would not, because spawned tasks may
// run in any order.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::Notify;

use crate::error::McpError;
use crate::protocol::jsonrpc::JsonRpcMessage;
use crate::transports::transport::{
    ListenerGuard, McpTransport, McpTransportSendOptions, TransportCloseListener,
    TransportErrorListener, TransportEvents, TransportMessageListener,
};

/// One end of a pair. Both ends hold each other, so neither is dropped while the pair lives.
pub struct InMemoryTransport {
    events: Arc<TransportEvents>,
    peer: Mutex<Option<Arc<InMemoryTransport>>>,
    started: Mutex<bool>,
    closed: Mutex<bool>,
    outbound: Mutex<VecDeque<JsonRpcMessage>>,
    wake: Notify,
    pump_started: AtomicBool,
}

impl Default for InMemoryTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryTransport {
    /// A transport with no peer yet. A standalone end needs [`InMemoryTransport::start_pump`] once it
    /// is in an `Arc`; [`create_in_memory_transport_pair`] does that for both ends.
    pub fn new() -> Self {
        Self {
            events: Arc::new(TransportEvents::new()),
            peer: Mutex::new(None),
            started: Mutex::new(false),
            closed: Mutex::new(false),
            outbound: Mutex::new(VecDeque::new()),
            wake: Notify::new(),
            pump_started: AtomicBool::new(false),
        }
    }

    /// Connect this end to `peer`. Fails when it already has a peer.
    pub fn connect_peer(&self, peer: Arc<InMemoryTransport>) -> Result<(), McpError> {
        let mut slot = self
            .peer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_some() {
            return Err(McpError::transport(
                "In-memory MCP transport already has a peer",
            ));
        }
        *slot = Some(peer);
        Ok(())
    }

    /// Report an error as the transport itself would, so tests can simulate a transport-level
    /// failure without a broken peer.
    pub fn emit_error(&self, error: &McpError) {
        self.events.emit_error(error);
    }

    /// The shared listener registry, which a wrapper re-emits through.
    pub fn events(&self) -> &Arc<TransportEvents> {
        &self.events
    }

    /// Start the task that delivers queued messages. Idempotent. The task holds only a `Weak`, so it
    /// cannot keep the transport alive; it ends when the transport is dropped or closed.
    pub fn start_pump(self: &Arc<Self>) {
        if self.pump_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(transport) = Weak::upgrade(&weak) {
                let next = {
                    let mut queue = transport
                        .outbound
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    queue.pop_front()
                };
                match next {
                    Some(message) => transport.deliver(message),
                    None => {
                        // Only now, with the queue empty, does closing stop the pump: a message
                        // queued just before the close is still delivered.
                        if transport.is_closed() {
                            return;
                        }
                        // Register before re-checking the queue, so a push between the two is seen.
                        let notified = transport.wake.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        let queued = !transport
                            .outbound
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .is_empty();
                        if !queued {
                            notified.await;
                        }
                    }
                }
            }
        });
    }

    fn is_started(&self) -> bool {
        *self
            .started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_closed(&self) -> bool {
        *self
            .closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Mark closed and fire close listeners. Returns whether this call did it.
    fn close_once(&self) -> bool {
        {
            let mut closed = self
                .closed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *closed {
                return false;
            }
            *closed = true;
        }
        self.events.emit_close();
        self.wake.notify_one();
        true
    }

    /// Deliver one message to the listeners.
    ///
    /// A queued message is delivered even after the transport closed, because it was sent while the
    /// connection was open: the original's delivery is a microtask that runs before the close it
    /// races with, and a port that dropped it would lose the last notification in a burst. `send`
    /// refuses new messages once closed, so nothing arrives after the queue is empty.
    fn deliver(&self, message: JsonRpcMessage) {
        self.events.emit_message(&message);
    }
}

#[async_trait::async_trait]
impl McpTransport for InMemoryTransport {
    async fn start(&self) -> Result<(), McpError> {
        if self.is_closed() {
            return Err(McpError::connection_closed());
        }
        *self
            .started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        Ok(())
    }

    async fn send(
        &self,
        message: JsonRpcMessage,
        _options: McpTransportSendOptions,
    ) -> Result<(), McpError> {
        if !self.is_started() || self.is_closed() {
            return Err(McpError::connection_closed());
        }
        let peer = self
            .peer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                McpError::connection_closed_with("In-memory MCP peer is not connected")
            })?;
        if !peer.is_started() || peer.is_closed() {
            return Err(McpError::connection_closed_with(
                "In-memory MCP peer is not connected",
            ));
        }
        // Handed over rather than cloned: the caller loses the value, which is what "sent" means.
        peer.outbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(message);
        peer.wake.notify_one();
        Ok(())
    }

    async fn close(&self) -> Result<(), McpError> {
        if !self.close_once() {
            return Ok(());
        }
        // Closing one end closes the other; `close_once` is idempotent, so this cannot recurse.
        let peer = self
            .peer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(peer) = peer {
            peer.close_once();
        }
        Ok(())
    }

    fn on_message(&self, listener: TransportMessageListener) -> ListenerGuard {
        self.events.on_message(listener)
    }

    fn on_error(&self, listener: TransportErrorListener) -> ListenerGuard {
        self.events.on_error(listener)
    }

    fn on_close(&self, listener: TransportCloseListener) -> ListenerGuard {
        self.events.on_close(listener)
    }
}

/// A connected pair, ready for `client.connect(pair.client)`.
pub struct InMemoryTransportPair {
    pub client: Arc<InMemoryTransport>,
    pub server: Arc<InMemoryTransport>,
}

/// Two transports, each the other's peer, with their delivery tasks running.
pub fn create_in_memory_transport_pair() -> InMemoryTransportPair {
    let client = Arc::new(InMemoryTransport::new());
    let server = Arc::new(InMemoryTransport::new());
    client
        .connect_peer(Arc::clone(&server))
        .expect("fresh transport has no peer");
    server
        .connect_peer(Arc::clone(&client))
        .expect("fresh transport has no peer");
    client.start_pump();
    server.start_pump();
    InMemoryTransportPair { client, server }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::jsonrpc::JsonRpcNotification;

    fn notification(method: &str) -> JsonRpcMessage {
        JsonRpcMessage::Notification(JsonRpcNotification {
            method: method.to_string(),
            params: None,
        })
    }

    async fn settle() {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn messages_arrive_in_order_after_the_send_returns() {
        let pair = create_in_memory_transport_pair();
        let received = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&received);
        let _guard = pair.server.on_message(Arc::new(move |message| {
            sink.lock().expect("messages").push(message.to_line());
        }));
        pair.client.start().await.expect("start");
        pair.server.start().await.expect("start");
        for method in ["notifications/a", "notifications/b", "notifications/c"] {
            pair.client
                .send(notification(method), McpTransportSendOptions::default())
                .await
                .expect("send");
        }
        assert!(received.lock().expect("messages").is_empty());
        settle().await;
        assert_eq!(
            *received.lock().expect("messages"),
            vec![
                r#"{"jsonrpc":"2.0","method":"notifications/a"}"#.to_string(),
                r#"{"jsonrpc":"2.0","method":"notifications/b"}"#.to_string(),
                r#"{"jsonrpc":"2.0","method":"notifications/c"}"#.to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn sending_before_start_fails_and_closing_closes_both_ends() {
        let pair = create_in_memory_transport_pair();
        let error = pair
            .server
            .send(notification("x"), McpTransportSendOptions::default())
            .await
            .expect_err("peer not started");
        assert!(error.is_connection_closed());

        pair.client.start().await.expect("start");
        pair.server.start().await.expect("start");
        let closed = Arc::new(Mutex::new(0));
        let counter = Arc::clone(&closed);
        let _guard = pair.server.on_close(Arc::new(move || {
            *counter.lock().expect("counter") += 1;
        }));
        pair.client.close().await.expect("close");
        assert_eq!(*closed.lock().expect("counter"), 1);
    }

    #[tokio::test]
    async fn a_second_peer_is_refused() {
        let pair = create_in_memory_transport_pair();
        let extra = Arc::new(InMemoryTransport::new());
        assert!(pair.client.connect_peer(extra).is_err());
    }
}
