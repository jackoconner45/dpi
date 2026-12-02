// The transport contract, ported from `transports/transport.ts`.
//
// An MCP transport owns framing and I/O and delivers individual JSON-RPC messages; the client owns
// request correlation, initialization, timeouts, cancellation, server requests and protocol-level
// helpers. Transports are shared (`Arc<dyn McpTransport>`) because the client keeps one while its
// background tasks - a child process's reader, an SSE consumer - also hold it.

use std::sync::{Arc, Mutex};

use crate::abort::AbortSignal;
use crate::error::McpError;
use crate::protocol::jsonrpc::JsonRpcMessage;

/// The largest message a transport accepts, so a hostile or broken peer cannot exhaust memory.
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

pub type TransportMessageListener = Arc<dyn Fn(&JsonRpcMessage) + Send + Sync>;
pub type TransportErrorListener = Arc<dyn Fn(&McpError) + Send + Sync>;
pub type TransportCloseListener = Arc<dyn Fn() + Send + Sync>;

/// What a send may be told about the caller giving up.
#[derive(Clone, Default)]
pub struct McpTransportSendOptions {
    /// Aborted once the sender no longer waits for a reply (the request was cancelled, timed out,
    /// answered, or the client closed). A transport must not dispatch the message after that, for
    /// example when retrying it after an authorization refresh. It does not undo a message already
    /// dispatched.
    pub signal: Option<AbortSignal>,
}

/// One end of a connection that speaks JSON-RPC.
#[async_trait::async_trait]
pub trait McpTransport: Send + Sync {
    /// Open the connection. Fails when it was closed, or already started.
    async fn start(&self) -> Result<(), McpError>;

    /// Deliver one message. The original awaits the write, so this does too.
    async fn send(
        &self,
        message: JsonRpcMessage,
        options: McpTransportSendOptions,
    ) -> Result<(), McpError>;

    /// Close the connection. Idempotent.
    async fn close(&self) -> Result<(), McpError>;

    /// Listen for messages. The returned handle unsubscribes when dropped.
    fn on_message(&self, listener: TransportMessageListener) -> ListenerGuard;

    /// Listen for transport errors.
    fn on_error(&self, listener: TransportErrorListener) -> ListenerGuard;

    /// Listen for the connection closing, which fires at most once.
    fn on_close(&self, listener: TransportCloseListener) -> ListenerGuard;

    /// Told the negotiated protocol version, which Streamable HTTP sends on every request. The
    /// default ignores it, as the original's optional `setProtocolVersion` does.
    fn set_protocol_version(&self, _version: &str) {}
}

/// Which listener list a guard removes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListenerKind {
    Message,
    Error,
    Close,
}

/// Removes a listener when dropped, the original's returned `() => this.listeners.delete(listener)`.
pub struct ListenerGuard {
    registry: Option<(Arc<TransportEvents>, ListenerKind, u64)>,
}

impl Drop for ListenerGuard {
    fn drop(&mut self) {
        if let Some((events, kind, id)) = self.registry.take() {
            events.remove(kind, id);
        }
    }
}

impl ListenerGuard {
    /// Unsubscribe now rather than at the end of scope, for code that keeps the guard.
    pub fn dispose(mut self) {
        self.registry = None;
    }
}

/// Listener bookkeeping shared by transports. `emit_close` fires at most once per transport.
/// Transports embed this and forward emissions to it.
#[derive(Default)]
pub struct TransportEvents {
    listeners: Mutex<Registry>,
}

#[derive(Default)]
struct Registry {
    next_id: u64,
    messages: Vec<(u64, TransportMessageListener)>,
    errors: Vec<(u64, TransportErrorListener)>,
    closes: Vec<(u64, TransportCloseListener)>,
    close_emitted: bool,
}

impl TransportEvents {
    pub fn new() -> Self {
        Self::default()
    }

    /// The number of message listeners, for tests that check a subscription was released.
    pub fn message_listener_count(&self) -> usize {
        self.lock().messages.len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn on_message(self: &Arc<Self>, listener: TransportMessageListener) -> ListenerGuard {
        let mut registry = self.lock();
        let id = registry.next_id;
        registry.next_id += 1;
        registry.messages.push((id, listener));
        drop(registry);
        ListenerGuard {
            registry: Some((Arc::clone(self), ListenerKind::Message, id)),
        }
    }

    pub fn on_error(self: &Arc<Self>, listener: TransportErrorListener) -> ListenerGuard {
        let mut registry = self.lock();
        let id = registry.next_id;
        registry.next_id += 1;
        registry.errors.push((id, listener));
        drop(registry);
        ListenerGuard {
            registry: Some((Arc::clone(self), ListenerKind::Error, id)),
        }
    }

    pub fn on_close(self: &Arc<Self>, listener: TransportCloseListener) -> ListenerGuard {
        let mut registry = self.lock();
        let id = registry.next_id;
        registry.next_id += 1;
        registry.closes.push((id, listener));
        drop(registry);
        ListenerGuard {
            registry: Some((Arc::clone(self), ListenerKind::Close, id)),
        }
    }

    fn remove(&self, kind: ListenerKind, id: u64) {
        let mut registry = self.lock();
        match kind {
            ListenerKind::Message => registry.messages.retain(|(key, _)| *key != id),
            ListenerKind::Error => registry.errors.retain(|(key, _)| *key != id),
            ListenerKind::Close => registry.closes.retain(|(key, _)| *key != id),
        }
    }

    /// Deliver a message to every listener. The listeners are copied out first, so a listener that
    /// subscribes or unsubscribes during delivery does not change this round.
    pub fn emit_message(&self, message: &JsonRpcMessage) {
        let listeners = self.lock().messages.clone();
        for (_, listener) in listeners {
            listener(message);
        }
    }

    /// Report an error to every error listener.
    pub fn emit_error(&self, error: &McpError) {
        let listeners = self.lock().errors.clone();
        for (_, listener) in listeners {
            listener(error);
        }
    }

    /// Fire the close listeners, at most once.
    pub fn emit_close(&self) {
        let listeners = {
            let mut registry = self.lock();
            if registry.close_emitted {
                return;
            }
            registry.close_emitted = true;
            registry.closes.clone()
        };
        for (_, listener) in listeners {
            listener();
        }
    }

    /// Whether close listeners have fired.
    pub fn close_emitted(&self) -> bool {
        self.lock().close_emitted
    }
}
