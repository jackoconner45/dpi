// Session-scoped resource cleanup: `session-resources.ts`.
//
// Code that holds resources for the life of one agent session (OAuth callback servers, token
// watchers, browser pages) registers a cleanup so the session teardown releases them. The registry
// is global because the original's is module-global: a `Set` of callbacks, and `cleanup` runs every
// one of them, collecting failures and reporting them together rather than stopping at the first.
//
// Measured from the original:
//
//   * A cleanup that throws does not stop the rest; the throw is an `AggregateError` with message
//     `Failed to cleanup session resources` whose `errors` are the individual failures.
//   * Unregistering (the function the registration returns) removes the cleanup, so teardown no
//     longer calls it.
//
// Deliberate difference: Rust has no `AggregateError`, so the failure is a `Vec<String>` of the
// individual messages carried alongside the fixed message. A cleanup that panics is treated like a
// cleanup that threw: it is caught, recorded, and the rest still run.

use std::sync::{Arc, Mutex, OnceLock};

/// One session teardown callback, mirroring `SessionResourceCleanup`.
pub type SessionResourceCleanup = Arc<dyn Fn(Option<&str>) + Send + Sync>;

fn registry() -> &'static Mutex<Vec<(usize, SessionResourceCleanup)>> {
    static REGISTRY: OnceLock<Mutex<Vec<(usize, SessionResourceCleanup)>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

fn next_id() -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// `registerSessionResourceCleanup`: run `cleanup` at the next session teardown.
pub fn register_session_resource_cleanup(
    cleanup: impl Fn(Option<&str>) + Send + Sync + 'static,
) -> impl Fn() {
    let id = next_id();
    let cleanup: SessionResourceCleanup = Arc::new(cleanup);
    registry()
        .lock()
        .expect("session cleanup registry is never poisoned")
        .push((id, Arc::clone(&cleanup)));
    move || {
        registry()
            .lock()
            .expect("session cleanup registry is never poisoned")
            .retain(|(existing, _)| *existing != id);
    }
}

/// The failure `cleanupSessionResources` reports when one or more cleanups fail.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionCleanupError {
    /// The individual cleanup failure messages, in registration order.
    pub errors: Vec<String>,
}

impl SessionCleanupError {
    /// The `AggregateError` message the original throws.
    #[must_use]
    pub fn message(&self) -> &'static str {
        "Failed to cleanup session resources"
    }
}

impl std::fmt::Display for SessionCleanupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message())
    }
}

impl std::error::Error for SessionCleanupError {}

/// `cleanupSessionResources`: run every registered cleanup, collecting failures.
///
/// A panic in one cleanup is caught and recorded like a thrown error: the rest still run.
pub fn cleanup_session_resources(session_id: Option<&str>) -> Result<(), SessionCleanupError> {
    let cleanups: Vec<SessionResourceCleanup> = registry()
        .lock()
        .expect("session cleanup registry is never poisoned")
        .iter()
        .map(|(_, cleanup)| Arc::clone(cleanup))
        .collect();
    let mut errors = Vec::new();
    for cleanup in cleanups {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cleanup(session_id)));
        if let Err(payload) = result {
            errors.push(payload_message(&payload));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(SessionCleanupError { errors })
    }
}

/// Best-effort message for a panicking cleanup, mirroring `String(error)`.
fn payload_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "[object Object]".to_string()
    }
}

/// Test-only: drop every registration, so tests do not observe each other.
#[cfg(test)]
pub(crate) fn clear_session_resource_cleanups() {
    registry()
        .lock()
        .expect("session cleanup registry is never poisoned")
        .clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn cleanups_run_with_the_session_id_and_unregister_removes_them() {
        let _guard = test_lock().lock().expect("test lock is never poisoned");
        clear_session_resource_cleanups();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = Arc::clone(&calls);
        let seen_clone = Arc::clone(&seen);
        let unregister = register_session_resource_cleanup(move |session| {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            seen_clone
                .lock()
                .expect("seen is never poisoned")
                .push(session.map(str::to_string));
        });
        let unregister_second = register_session_resource_cleanup(|_| {});
        unregister_second();
        cleanup_session_resources(Some("s1")).expect("clean");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            seen.lock().expect("seen is never poisoned").clone(),
            vec![Some("s1".to_string())]
        );
        unregister();
        cleanup_session_resources(Some("s2")).expect("clean");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        clear_session_resource_cleanups();
    }

    #[test]
    fn one_failure_does_not_stop_the_rest_and_aggregates() {
        use std::sync::Mutex as StdMutex;
        let _guard = test_lock().lock().expect("test lock is never poisoned");
        clear_session_resource_cleanups();
        let ran = Arc::new(StdMutex::new(Vec::new()));
        let ran_first = Arc::clone(&ran);
        let _first = register_session_resource_cleanup(move |_| {
            ran_first
                .lock()
                .expect("ran is never poisoned")
                .push("first");
            panic!("boom");
        });
        let ran_second = Arc::clone(&ran);
        let _second = register_session_resource_cleanup(move |_| {
            ran_second
                .lock()
                .expect("ran is never poisoned")
                .push("second");
        });
        let error = cleanup_session_resources(None).expect_err("fails");
        assert_eq!(error.message(), "Failed to cleanup session resources");
        assert_eq!(error.errors, vec!["boom".to_string()]);
        assert_eq!(
            ran.lock().expect("ran is never poisoned").clone(),
            vec!["first", "second"]
        );
        clear_session_resource_cleanups();
    }
}
