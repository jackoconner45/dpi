// Claude's strict-tool limits, remembered per session: `api/strict-tool-limits.ts`.
//
// Claude rejects a request whose strict tools exceed its grammar limits (measured: 20 strict tools,
// and 16 optional or union-typed parameters across all strict tools) with one of three messages.
// Once a session's tool set has been rejected, its later requests send `strict: "prefer"` tools
// non-strict right away: the tool set rarely changes between turns, so retrying strict would repeat
// the rejection, and switching back would rewrite the tool definitions and miss the prompt cache.
//
// The registry is process-wide in the original (a module-level `Set`), and deliberately so: the
// Anthropic and Bedrock providers run the same Claude limits and a session that switched providers
// must not pay the rejection twice. [`strict_tool_limit_sessions`] is that singleton; the type is
// separate so a test drives its own instance instead of the one every other test shares.
//
// The cap exists for library users that never report a session end: a dropped session merely pays
// one more rejection, so dropping the oldest entry is safe.

use std::sync::{Mutex, OnceLock};

/// The messages Claude sends when a request's strict tools exceed its limits.
const STRICT_TOOL_LIMIT_ERROR_MESSAGES: [&str; 3] = [
    "The compiled grammar is too large",
    "Too many strict tools (",
    "Schemas contains too many parameters with union types (",
];

/// How many sessions the registry keeps.
pub const MAX_SESSIONS_OVER_STRICT_TOOL_LIMITS: usize = 10_000;

/// `isStrictToolLimitErrorMessage`: whether a provider error says the strict tools were too large.
#[must_use]
pub fn is_strict_tool_limit_error_message(message: &str) -> bool {
    STRICT_TOOL_LIMIT_ERROR_MESSAGES
        .iter()
        .any(|limit_message| message.contains(limit_message))
}

/// Sessions whose strict tools Claude rejected for exceeding its limits.
///
/// Sessions are kept oldest first, so the cap drops the oldest, which is what the original's
/// re-inserted `Set` order does. A `Vec` is the right shape at this size: marking happens once per
/// session and the set is capped at ten thousand entries.
#[derive(Debug, Default)]
pub struct StrictToolLimitSessions {
    sessions: Mutex<Vec<String>>,
}

impl StrictToolLimitSessions {
    /// An empty registry.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            sessions: Mutex::new(Vec::new()),
        }
    }

    /// `markStrictToolLimitsExceeded`: record that a session's strict tools were rejected.
    ///
    /// A call without a session does nothing: the original has no per-request state to attach the
    /// fact to when the caller passes no `sessionId`.
    pub fn mark_exceeded(&self, session_id: Option<&str>) {
        let Some(session_id) = session_id else {
            return;
        };
        let mut sessions = self.sessions.lock().expect("the registry is not poisoned");
        if sessions.iter().any(|known| known == session_id) {
            return;
        }
        sessions.push(session_id.to_string());
        if sessions.len() > MAX_SESSIONS_OVER_STRICT_TOOL_LIMITS {
            sessions.remove(0);
        }
    }

    /// `hasExceededStrictToolLimits`: whether an earlier request of this session was rejected.
    #[must_use]
    pub fn has_exceeded(&self, session_id: Option<&str>) -> bool {
        let Some(session_id) = session_id else {
            return false;
        };
        self.sessions
            .lock()
            .expect("the registry is not poisoned")
            .iter()
            .any(|known| known == session_id)
    }

    /// `cleanupSessionResources`: forget one session, or every session when none is named.
    pub fn cleanup_session(&self, session_id: Option<&str>) {
        let mut sessions = self.sessions.lock().expect("the registry is not poisoned");
        match session_id {
            Some(session_id) => sessions.retain(|known| known != session_id),
            None => sessions.clear(),
        }
    }

    /// The number of recorded sessions, for tests and for a caller that reports memory use.
    #[must_use]
    pub fn len(&self) -> usize {
        self.sessions
            .lock()
            .expect("the registry is not poisoned")
            .len()
    }

    /// Whether no session is recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The process-wide registry the adapters share.
///
/// A `OnceLock` because the original is one module-level `Set`: constructing the registry per call
/// site would let the Anthropic and Bedrock adapters disagree about a session they both serve.
#[must_use]
pub fn strict_tool_limit_sessions() -> &'static StrictToolLimitSessions {
    static SESSIONS: OnceLock<StrictToolLimitSessions> = OnceLock::new();
    SESSIONS.get_or_init(StrictToolLimitSessions::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_of_the_three_measured_messages_is_recognised() {
        assert!(is_strict_tool_limit_error_message(
            "400 The compiled grammar is too large, which would cause performance issues."
        ));
        assert!(is_strict_tool_limit_error_message(
            "400 Too many strict tools (21 > 20)"
        ));
        assert!(is_strict_tool_limit_error_message(
            "400 Schemas contains too many parameters with union types (17 > 16)"
        ));
    }

    #[test]
    fn an_unrelated_error_is_not_a_limit_error() {
        assert!(!is_strict_tool_limit_error_message(
            "400 invalid_request_error"
        ));
        assert!(!is_strict_tool_limit_error_message(""));
        assert!(!is_strict_tool_limit_error_message("too many strict tools"));
    }

    #[test]
    fn a_marked_session_keeps_the_fact_and_an_unmarked_one_is_false() {
        let sessions = StrictToolLimitSessions::new();
        sessions.mark_exceeded(Some("s1"));
        assert!(sessions.has_exceeded(Some("s1")));
        assert!(!sessions.has_exceeded(Some("s2")));
    }

    #[test]
    fn a_missing_session_is_never_marked_or_reported() {
        let sessions = StrictToolLimitSessions::new();
        sessions.mark_exceeded(None);
        assert!(!sessions.has_exceeded(None));
        assert!(sessions.is_empty());
    }

    #[test]
    fn marking_twice_keeps_one_entry() {
        let sessions = StrictToolLimitSessions::new();
        sessions.mark_exceeded(Some("s1"));
        sessions.mark_exceeded(Some("s1"));
        assert_eq!(sessions.len(), 1);
    }

    #[test]
    fn the_cap_drops_the_oldest_session() {
        let sessions = StrictToolLimitSessions::new();
        for index in 0..=MAX_SESSIONS_OVER_STRICT_TOOL_LIMITS {
            sessions.mark_exceeded(Some(&format!("s{index}")));
        }
        assert_eq!(sessions.len(), MAX_SESSIONS_OVER_STRICT_TOOL_LIMITS);
        assert!(!sessions.has_exceeded(Some("s0")), "the oldest is dropped");
        assert!(sessions.has_exceeded(Some("s10000")));
    }

    #[test]
    fn cleanup_forgets_one_session_or_all_of_them() {
        let sessions = StrictToolLimitSessions::new();
        sessions.mark_exceeded(Some("a"));
        sessions.mark_exceeded(Some("b"));
        sessions.cleanup_session(Some("a"));
        assert!(!sessions.has_exceeded(Some("a")));
        assert!(sessions.has_exceeded(Some("b")));
        sessions.cleanup_session(None);
        assert!(sessions.is_empty());
    }

    #[test]
    fn the_shared_registry_is_one_instance() {
        assert!(std::ptr::eq(
            strict_tool_limit_sessions(),
            strict_tool_limit_sessions()
        ));
    }
}
