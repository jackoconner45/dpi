// The Codex transport's debug counters: `OpenAICodexWebSocketDebugStats` and the module-level maps
// behind `getOpenAICodexWebSocketDebugStats`/`resetOpenAICodexWebSocketDebugStats` in
// `api/openai-codex-responses.ts`.
//
// These are observability, not behaviour: nothing in the request path reads them. Two things about
// them are still decisions a later layer depends on:
//
//   * **The counters are per session and module-level.** A session id accumulates across requests,
//     and the "this session fell back to SSE" mark survives the requests that set it, because that
//     mark is what makes every later request in the session skip the socket.
//   * **Absent members stay absent.** `deltaRequests` and `lastPreviousResponseId` are only written
//     when a request carried a continuation id, so the object a caller reads has no key at all,
//     rather than a zero or a null.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};

/// `OpenAICodexWebSocketDebugStats`: what one session's socket transport did.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSocketDebugStats {
    /// Requests the socket transport attempted.
    pub requests: u64,
    /// Sockets opened.
    pub connections_created: u64,
    /// Sockets taken from the session cache.
    pub connections_reused: u64,
    /// Requests that asked for the cached-context continuation.
    pub cached_context_requests: u64,
    /// Requests whose body carried `store: true`.
    pub store_true_requests: u64,
    /// Requests that sent the whole input.
    pub full_context_requests: u64,
    /// Requests that sent only a delta.
    pub delta_requests: u64,
    /// The `input` item count of the last request.
    pub last_input_items: u64,
    /// The `input` item count of the last delta request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_delta_input_items: Option<u64>,
    /// The `previous_response_id` of the last delta request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_previous_response_id: Option<String>,
    /// Socket failures recorded.
    pub websocket_failures: u64,
    /// Times the session was marked as falling back to SSE.
    pub sse_fallbacks: u64,
    /// Whether the session is currently marked as falling back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_fallback_active: Option<bool>,
    /// The last socket failure's message.
    ///
    /// Spelled out because the original's field is `lastWebSocketError`: a camelCase derivation from
    /// `last_websocket_error` would produce `lastWebsocketError`, and the package exports this type.
    #[serde(
        rename = "lastWebSocketError",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_websocket_error: Option<String>,
}

fn stats_map() -> MutexGuard<'static, HashMap<String, WebSocketDebugStats>> {
    static STATS: OnceLock<Mutex<HashMap<String, WebSocketDebugStats>>> = OnceLock::new();
    STATS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("the Codex stats map is not poisoned")
}

fn fallback_sessions() -> MutexGuard<'static, HashSet<String>> {
    static SESSIONS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SESSIONS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .expect("the Codex fallback set is not poisoned")
}

/// `getOpenAICodexWebSocketDebugStats`: a copy of the session's counters, if it has any.
#[must_use]
pub fn get_openai_codex_websocket_debug_stats(session_id: &str) -> Option<WebSocketDebugStats> {
    stats_map().get(session_id).cloned()
}

/// `resetOpenAICodexWebSocketDebugStats`: forget one session's counters and fallback mark, or all of
/// them when no session is named.
pub fn reset_openai_codex_websocket_debug_stats(session_id: Option<&str>) {
    match session_id {
        Some(session_id) => {
            stats_map().remove(session_id);
            fallback_sessions().remove(session_id);
        }
        None => {
            stats_map().clear();
            fallback_sessions().clear();
        }
    }
}

/// `isWebSocketSseFallbackActive`: whether this session has already fallen back.
#[must_use]
pub fn is_websocket_sse_fallback_active(session_id: Option<&str>) -> bool {
    session_id.is_some_and(|session_id| fallback_sessions().contains(session_id))
}

/// `recordWebSocketSseFallback`: count one fallback for the session.
pub(crate) fn record_websocket_sse_fallback(session_id: Option<&str>) {
    let Some(session_id) = session_id else {
        return;
    };
    {
        let mut stats = stats_map();
        let entry = stats.entry(session_id.to_string()).or_default();
        entry.sse_fallbacks += 1;
        entry.websocket_fallback_active = Some(fallback_sessions().contains(session_id));
    }
}

/// `recordWebSocketFailure`: mark the session, and record the failure's message.
pub(crate) fn record_websocket_failure(
    session_id: Option<&str>,
    error: &crate::codex::errors::CodexError,
) {
    let Some(session_id) = session_id else {
        return;
    };
    fallback_sessions().insert(session_id.to_string());
    let mut stats = stats_map();
    let entry = stats.entry(session_id.to_string()).or_default();
    entry.websocket_failures += 1;
    entry.last_websocket_error = Some(error.message().to_string());
    entry.websocket_fallback_active = Some(true);
}

/// Applies one request's counters to its session.
///
/// Takes the values rather than holding the map across the request: the counters are written once,
/// after the request body is known, as `processWebSocketStream` does.
pub(crate) fn record_request(session_id: Option<&str>, update: RequestCounters) {
    let Some(session_id) = session_id else {
        return;
    };
    let mut stats = stats_map();
    let entry = stats.entry(session_id.to_string()).or_default();
    entry.requests += 1;
    if update.reused {
        entry.connections_reused += 1;
    } else {
        entry.connections_created += 1;
    }
    if update.cached_context {
        entry.cached_context_requests += 1;
    }
    if update.store_true {
        entry.store_true_requests += 1;
    }
    entry.last_input_items = update.last_input_items;
    match update.previous_response_id {
        Some(previous_response_id) => {
            entry.delta_requests += 1;
            entry.last_delta_input_items = Some(update.last_input_items);
            entry.last_previous_response_id = Some(previous_response_id);
        }
        None => {
            entry.full_context_requests += 1;
            entry.last_delta_input_items = None;
            entry.last_previous_response_id = None;
        }
    }
}

/// What one socket request contributes to its session's counters.
pub(crate) struct RequestCounters {
    /// Whether the socket came from the cache.
    pub reused: bool,
    /// Whether the cached-context continuation was used.
    pub cached_context: bool,
    /// Whether the body carried `store: true`.
    pub store_true: bool,
    /// The request's `input` item count.
    pub last_input_items: u64,
    /// The continuation id the request carried, when it sent a delta.
    pub previous_response_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::errors::CodexError;

    /// These tests share the process-global stats map, and `reset(None)` clears every session - so a
    /// sibling running in parallel wiped the session another test was about to read, which failed
    /// only under a loaded machine. One lock for the module is the whole fix.
    static STATS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn locked() -> std::sync::MutexGuard<'static, ()> {
        STATS_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    #[test]
    fn the_counters_accumulate_per_session_and_reset() {
        let _guard = locked();
        reset_openai_codex_websocket_debug_stats(None);
        record_request(
            Some("s1"),
            RequestCounters {
                reused: false,
                cached_context: true,
                store_true: false,
                last_input_items: 3,
                previous_response_id: None,
            },
        );
        record_request(
            Some("s1"),
            RequestCounters {
                reused: true,
                cached_context: true,
                store_true: true,
                last_input_items: 1,
                previous_response_id: Some("resp_1".to_string()),
            },
        );
        let stats = get_openai_codex_websocket_debug_stats("s1").expect("stats");
        assert_eq!(stats.requests, 2);
        assert_eq!(stats.connections_created, 1);
        assert_eq!(stats.connections_reused, 1);
        assert_eq!(stats.cached_context_requests, 2);
        assert_eq!(stats.store_true_requests, 1);
        assert_eq!(stats.full_context_requests, 1);
        assert_eq!(stats.delta_requests, 1);
        assert_eq!(stats.last_input_items, 1);
        assert_eq!(stats.last_delta_input_items, Some(1));
        assert_eq!(stats.last_previous_response_id.as_deref(), Some("resp_1"));
        reset_openai_codex_websocket_debug_stats(Some("s1"));
        assert!(get_openai_codex_websocket_debug_stats("s1").is_none());
    }

    #[test]
    fn a_failure_marks_the_session_for_every_later_request() {
        let _guard = locked();
        reset_openai_codex_websocket_debug_stats(None);
        assert!(!is_websocket_sse_fallback_active(Some("s2")));
        record_websocket_failure(
            Some("s2"),
            &CodexError::Message("WebSocket transport is not available".to_string()),
        );
        assert!(is_websocket_sse_fallback_active(Some("s2")));
        let stats = get_openai_codex_websocket_debug_stats("s2").expect("stats");
        assert_eq!(stats.websocket_failures, 1);
        assert_eq!(stats.websocket_fallback_active, Some(true));
        assert_eq!(
            stats.last_websocket_error.as_deref(),
            Some("WebSocket transport is not available")
        );
        record_websocket_sse_fallback(Some("s2"));
        let stats = get_openai_codex_websocket_debug_stats("s2").expect("stats");
        assert_eq!(stats.sse_fallbacks, 1);
        reset_openai_codex_websocket_debug_stats(None);
    }

    #[test]
    fn an_absent_session_records_nothing() {
        let _guard = locked();
        reset_openai_codex_websocket_debug_stats(None);
        record_websocket_failure(None, &CodexError::Message("x".to_string()));
        record_websocket_sse_fallback(None);
        record_request(
            None,
            RequestCounters {
                reused: false,
                cached_context: false,
                store_true: false,
                last_input_items: 0,
                previous_response_id: None,
            },
        );
        assert!(!is_websocket_sse_fallback_active(None));
    }
}
