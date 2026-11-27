// The in-memory credential store: `auth/credential-store.ts`.
//
// One credential per provider, with three behaviours a caller depends on and each measured from the
// original:
//
//   1. **Writes for one provider are serialized.** Two `modify` calls on the same provider run one
//      after the other - measured order `first:start, first:end, second:start` - so a
//      read-modify-write is never interleaved with another. Writes for *different* providers run
//      concurrently (`a:start, b:start, a:end`), so serialization is per provider and not global.
//   2. **`modify` returns `next ?? current`.** A callback that returns `None` leaves the stored
//      credential and returns the existing one, so "declined to change" and "no change" look the
//      same to the caller; for a provider with nothing stored it returns `None`.
//   3. **Every operation checks the signal first**, including `read` and `list`. Measured: an
//      aborted read/list/delete/modify all throw, and the stored credential survives.
//
// The abort check in `modify` runs twice - once before the task and once after the callback - which
// is what stops a cancellation that arrives *during* the callback from committing its result.
//
// The trait is `Send + Sync` with interior mutability because a store is shared the way the original's
// single object is, and a task holds it across an await.
//
// Not ported: `raceWithAbortSignal`, which in the original rejects the returned promise when the
// signal fires mid-task. Here the same guarantee comes from checking the signal after the task runs,
// so a cancelled `modify` cannot commit; the difference is that the original can return earlier than
// the task finishes, which matters only for how promptly a caller observes the cancellation.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use crate::auth::{Credential, ModelsError, Signal};

/// `CredentialInfo`: the provider and type, without the secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialInfo {
    /// The provider the credential belongs to.
    pub provider_id: String,
    /// `"api_key"` or `"oauth"`.
    pub credential_type: &'static str,
}

/// `CredentialStore`: one credential per provider.
///
/// `modify` is the only write, so a caller cannot replace a credential without seeing the current one;
/// that is what makes a token refresh safe against a concurrent login.
pub trait CredentialStore: Send + Sync {
    /// The stored credential, or `None`.
    fn read(&self, provider_id: &str, signal: &Signal) -> Result<Option<Credential>, ModelsError>;

    /// Every stored credential's provider and type.
    fn list(&self, signal: &Signal) -> Result<Vec<CredentialInfo>, ModelsError>;

    /// Apply `change` to the current credential and store what it returns.
    ///
    /// A `None` from `change` leaves the store alone and returns the existing credential, which is
    /// why the return is the *resulting* credential rather than the callback's value.
    fn modify(
        &self,
        provider_id: &str,
        signal: &Signal,
        change: &mut dyn FnMut(Option<&Credential>) -> Option<Credential>,
    ) -> Result<Option<Credential>, ModelsError>;

    /// Drop the credential. Absent is not an error.
    fn delete(&self, provider_id: &str, signal: &Signal) -> Result<(), ModelsError>;
}

/// `InMemoryCredentialStore`.
#[derive(Debug, Default)]
pub struct InMemoryCredentialStore {
    credentials: Mutex<HashMap<String, Credential>>,
    /// One lock per provider: a task for `a` never waits on a task for `b`.
    chains: Mutex<HashMap<String, std::sync::Arc<Mutex<()>>>>,
}

impl InMemoryCredentialStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn credentials(&self) -> MutexGuard<'_, HashMap<String, Credential>> {
        self.credentials
            .lock()
            .expect("the credentials lock is not poisoned")
    }

    /// The per-provider lock, created on first use.
    fn provider_lock(&self, provider_id: &str) -> std::sync::Arc<Mutex<()>> {
        let mut chains = self.chains.lock().expect("the chains lock is not poisoned");
        std::sync::Arc::clone(
            chains
                .entry(provider_id.to_string())
                .or_insert_with(|| std::sync::Arc::new(Mutex::new(()))),
        )
    }
}

impl CredentialStore for InMemoryCredentialStore {
    fn read(&self, provider_id: &str, signal: &Signal) -> Result<Option<Credential>, ModelsError> {
        // Checked before the lookup: a cancelled caller must not be served.
        signal.check()?;
        Ok(self.credentials().get(provider_id).cloned())
    }

    fn list(&self, signal: &Signal) -> Result<Vec<CredentialInfo>, ModelsError> {
        signal.check()?;
        Ok(self
            .credentials()
            .iter()
            .map(|(provider_id, credential)| CredentialInfo {
                provider_id: provider_id.clone(),
                credential_type: credential.type_name(),
            })
            .collect())
    }

    fn modify(
        &self,
        provider_id: &str,
        signal: &Signal,
        change: &mut dyn FnMut(Option<&Credential>) -> Option<Credential>,
    ) -> Result<Option<Credential>, ModelsError> {
        // The per-provider lock is what serializes two writes for one provider while leaving other
        // providers free.
        let chain = self.provider_lock(provider_id);
        let guard = chain.lock().expect("the provider chain is not poisoned");

        signal.check()?;
        let current = self.credentials().get(provider_id).cloned();
        let next = change(current.as_ref());
        // Checked again after the callback: a cancellation that arrived while it ran must not commit.
        signal.check()?;
        let outcome = match next {
            Some(next) => {
                self.credentials()
                    .insert(provider_id.to_string(), next.clone());
                Some(next)
            }
            // `next ?? current`: declining to change returns what was already there.
            None => current,
        };
        drop(guard);
        Ok(outcome)
    }

    fn delete(&self, provider_id: &str, signal: &Signal) -> Result<(), ModelsError> {
        let chain = self.provider_lock(provider_id);
        let guard = chain.lock().expect("the provider chain is not poisoned");
        signal.check()?;
        self.credentials().remove(provider_id);
        drop(guard);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Signal;
    use pi_ai_core::CancelToken;

    fn api_key(key: &str) -> Credential {
        Credential::ApiKey {
            key: Some(key.to_string()),
            env: None,
            extra: Default::default(),
        }
    }

    fn live() -> Signal {
        Signal::new(None)
    }

    fn cancelled() -> Signal {
        let token = CancelToken::new();
        token.cancel();
        Signal::new(Some(&token))
    }

    #[test]
    fn a_missing_credential_reads_as_none() {
        let store = InMemoryCredentialStore::new();
        assert_eq!(store.read("p", &live()).expect("reads"), None);
        assert!(store.list(&live()).expect("lists").is_empty());
    }

    #[test]
    fn modify_stores_what_the_callback_returns() {
        let store = InMemoryCredentialStore::new();
        let stored = store
            .modify("p", &live(), &mut |current| {
                assert!(current.is_none(), "nothing stored yet");
                Some(api_key("k1"))
            })
            .expect("modifies");
        assert_eq!(stored, Some(api_key("k1")));
        assert_eq!(
            store.read("p", &live()).expect("reads"),
            Some(api_key("k1"))
        );
    }

    /// Measured: a callback that declines leaves the store alone and returns the existing credential,
    /// so a caller cannot tell "no change" from "declined".
    #[test]
    fn a_declining_callback_keeps_and_returns_the_current_credential() {
        let store = InMemoryCredentialStore::new();
        store
            .modify("p", &live(), &mut |_| Some(api_key("k1")))
            .expect("modifies");
        let outcome = store.modify("p", &live(), &mut |_| None).expect("modifies");
        assert_eq!(outcome, Some(api_key("k1")), "returns the current one");
        assert_eq!(
            store.read("p", &live()).expect("reads"),
            Some(api_key("k1"))
        );
    }

    /// A declining callback for a provider with nothing stored returns nothing.
    #[test]
    fn a_declining_callback_with_no_current_credential_returns_none() {
        let store = InMemoryCredentialStore::new();
        assert_eq!(
            store.modify("q", &live(), &mut |_| None).expect("modifies"),
            None
        );
    }

    #[test]
    fn the_callback_sees_the_current_credential() {
        let store = InMemoryCredentialStore::new();
        store
            .modify("p", &live(), &mut |_| Some(api_key("k1")))
            .expect("modifies");
        store
            .modify("p", &live(), &mut |current| {
                assert_eq!(current, Some(&api_key("k1")), "sees what is stored");
                Some(api_key("k2"))
            })
            .expect("modifies");
        assert_eq!(
            store.read("p", &live()).expect("reads"),
            Some(api_key("k2"))
        );
    }

    #[test]
    fn list_reports_the_provider_and_type_without_the_secret() {
        let store = InMemoryCredentialStore::new();
        store
            .modify("p", &live(), &mut |_| Some(api_key("secret-value")))
            .expect("modifies");
        let listed = store.list(&live()).expect("lists");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].provider_id, "p");
        assert_eq!(listed[0].credential_type, "api_key");
        // The info carries no key at all, which is what makes it safe to show in a status UI.
        assert!(!format!("{listed:?}").contains("secret-value"));
    }

    #[test]
    fn delete_removes_and_deleting_an_absent_entry_is_fine() {
        let store = InMemoryCredentialStore::new();
        store
            .modify("p", &live(), &mut |_| Some(api_key("k1")))
            .expect("modifies");
        store.delete("p", &live()).expect("deletes");
        assert_eq!(store.read("p", &live()).expect("reads"), None);
        store.delete("p", &live()).expect("deletes again");
    }

    /// Measured: every operation refuses a cancelled signal, including the reads, and the stored
    /// credential survives.
    #[test]
    fn every_operation_refuses_a_cancelled_signal() {
        let store = InMemoryCredentialStore::new();
        store
            .modify("p", &live(), &mut |_| Some(api_key("k1")))
            .expect("modifies");
        assert_eq!(
            store.read("p", &cancelled()).map(|_| ()),
            Err(crate::auth::ModelsError::aborted())
        );
        assert!(store.list(&cancelled()).is_err());
        assert!(store.delete("p", &cancelled()).is_err());
        assert!(
            store
                .modify("p", &cancelled(), &mut |_| Some(api_key("k2")))
                .is_err()
        );
        // The refused operations changed nothing.
        assert_eq!(
            store.read("p", &live()).expect("reads"),
            Some(api_key("k1"))
        );
    }

    /// A cancellation that arrives *during* the callback must not commit its result: the check runs
    /// again after the callback, which is the reason it is there twice.
    #[test]
    fn a_cancellation_during_the_callback_does_not_commit() {
        let store = InMemoryCredentialStore::new();
        store
            .modify("p", &live(), &mut |_| Some(api_key("k1")))
            .expect("modifies");

        let token = CancelToken::new();
        let signal = Signal::new(Some(&token));
        let outcome = store.modify("p", &signal, &mut |_| {
            // The caller cancels while the callback is running.
            token.cancel();
            Some(api_key("k2"))
        });
        assert!(outcome.is_err(), "the late result is refused");
        assert_eq!(
            store.read("p", &live()).expect("reads"),
            Some(api_key("k1")),
            "the earlier credential survived"
        );
    }

    /// Two writes for the SAME provider are serialized: the second cannot enter its callback while
    /// the first is inside its own. Measured on the original as the order
    /// `first:start, first:end, second:start`.
    #[test]
    fn two_writes_for_one_provider_do_not_interleave() {
        let store = std::sync::Arc::new(InMemoryCredentialStore::new());
        let (inside, entered) = std::sync::mpsc::channel::<()>();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (second_ran, saw_second) = std::sync::mpsc::channel::<()>();

        let first = {
            let store = std::sync::Arc::clone(&store);
            std::thread::spawn(move || {
                store
                    .modify("p", &live(), &mut |_| {
                        inside.send(()).expect("signals");
                        held.recv().expect("released");
                        Some(api_key("first"))
                    })
                    .expect("modifies");
            })
        };
        entered.recv().expect("the first write is inside");

        // The second write starts while the first holds the provider; it must not enter its callback.
        let second = {
            let store = std::sync::Arc::clone(&store);
            std::thread::spawn(move || {
                store
                    .modify("p", &live(), &mut |_| {
                        second_ran.send(()).expect("signals");
                        Some(api_key("second"))
                    })
                    .expect("modifies");
            })
        };
        // It has not entered yet: nothing has arrived on the channel.
        assert!(
            saw_second
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "the second write entered its callback while the first held the provider"
        );

        release.send(()).expect("releases the first");
        saw_second
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the second entered once the first finished");
        first.join().expect("joins");
        second.join().expect("joins");
        assert_eq!(
            store.read("p", &live()).expect("reads"),
            Some(api_key("second")),
            "the later write wins"
        );
    }

    /// The lock is per provider: a write for one provider cannot block another. Two threads make
    /// this real - a global lock would deadlock or serialize them, and the second provider's write
    /// would not complete while the first is held.
    #[test]
    fn a_write_for_one_provider_does_not_block_another() {
        let store = std::sync::Arc::new(InMemoryCredentialStore::new());
        let (inside, release) = std::sync::mpsc::channel::<()>();
        let (done, finished) = std::sync::mpsc::channel::<()>();

        // Thread one holds provider `a`'s callback open.
        let holder = std::sync::Arc::clone(&store);
        let first = std::thread::spawn(move || {
            holder
                .modify("a", &live(), &mut |_| {
                    inside.send(()).expect("signals");
                    // Wait until the other thread has finished its write.
                    finished.recv().expect("released");
                    Some(api_key("ka"))
                })
                .expect("modifies");
        });

        // While `a` is mid-callback, `b` must be writable from the main thread.
        release
            .recv()
            .expect("the first write is inside its callback");
        store
            .modify("b", &live(), &mut |_| Some(api_key("kb")))
            .expect("b is not blocked by a");
        done.send(()).expect("releases");
        first.join().expect("joins");

        assert_eq!(
            store.read("b", &live()).expect("reads"),
            Some(api_key("kb"))
        );
        assert_eq!(
            store.read("a", &live()).expect("reads"),
            Some(api_key("ka"))
        );
    }
}
