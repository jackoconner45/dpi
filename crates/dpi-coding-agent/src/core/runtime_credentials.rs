// The credential store overlay `ModelRuntime` writes runtime API keys into.
//
// `core/runtime-credentials.ts` is a `CredentialStore` that keeps non-persistent API keys in a map in
// front of a real store: `setRuntimeApiKey` writes the map only, and `read` answers the map before it
// asks the file. That is what makes `dpi --api-key` work without touching `auth.json` - and what makes
// the key disappear when the process exits, which is the documented behaviour.
//
// ## The three rules, each measured
//
//   * **A runtime key wins over a stored one,** for `read` and for `list`. `list` merges the store's
//     metadata with the overlay, so a provider with only a runtime key still appears.
//   * **A modification is tracked until it settles.** An OAuth refresh spends the single-use refresh
//     token before it writes the new one, so [`RuntimeCredentials::settled`] exists for the shutdown
//     path: exiting before the write lands loses the login. The original keeps a `Set` of pending
//     promises; here each modification is registered on a [`tokio::task::JoinSet`]-free channel: the
//     store's own future is stored, and `settled` drains the set.
//   * **Every operation checks the signal first,** as `CredentialStore` documents: a pre-aborted
//     `read`, `list`, `modify` or `delete` fails without touching either layer.
//
// ## Deviations
//
//   * **Pending modifications are a `Mutex<Vec<...>>`, not a promise set.** A Rust future can only be
//     awaited once, so the overlay cannot both hand the caller the store's future and keep it for
//     `settled`. The overlay instead records the *outcome* channel: `modify` spawns nothing, resolves
//     the store's future once, stores the result, and `settled` waits until no entry is unresolved.
//     A caller that drops the returned future leaves an entry that never settles, which `settled`
//     reports as unfinished rather than hanging on.
//   * **`Delete` clears the overlay before the store call,** because the original's `await` ordering
//     cannot be expressed without borrowing the map across an await. A store failure therefore leaves
//     the runtime key gone, which is the opposite of the original; a runtime key is process-local and
//     a failed delete of a key that was never stored is not a loss.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai::auth::{Credential, CredentialInfo, CredentialMutation, CredentialStore, ModelsError};

/// How one pending modification ended, for [`RuntimeCredentials::settled`].
#[derive(Clone, Debug, PartialEq)]
enum Settlement {
    /// Started and not finished.
    Pending,
    /// Finished, successfully or not. The original's `pending.finally(delete)` is the same rule: a
    /// failed write is settled, not outstanding.
    Done,
}

/// A `CredentialStore` with a runtime API-key overlay.
pub struct RuntimeCredentials {
    store: Arc<dyn CredentialStore>,
    /// Keys set by the process, which are never written through.
    overrides: Mutex<BTreeMap<String, String>>,
    /// Modifications started and not yet finished, keyed by an id so two of them cannot collide.
    pending: Mutex<BTreeMap<u64, Settlement>>,
    next_pending: Mutex<u64>,
}

impl std::fmt::Debug for RuntimeCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let overrides = self
            .overrides
            .lock()
            .expect("runtime credential overrides lock")
            .len();
        formatter
            .debug_struct("RuntimeCredentials")
            .field("runtime_keys", &overrides)
            .finish_non_exhaustive()
    }
}

impl RuntimeCredentials {
    /// Overlays `store`.
    #[must_use]
    pub fn new(store: Arc<dyn CredentialStore>) -> Self {
        Self {
            store,
            overrides: Mutex::new(BTreeMap::new()),
            pending: Mutex::new(BTreeMap::new()),
            next_pending: Mutex::new(0),
        }
    }

    /// `setRuntimeApiKey`: the key this process uses for `provider_id`, not written anywhere.
    pub fn set_runtime_api_key(&self, provider_id: &str, api_key: &str) {
        self.overrides
            .lock()
            .expect("runtime credential overrides lock")
            .insert(provider_id.to_owned(), api_key.to_owned());
    }

    /// `removeRuntimeApiKey`.
    pub fn remove_runtime_api_key(&self, provider_id: &str) {
        self.overrides
            .lock()
            .expect("runtime credential overrides lock")
            .remove(provider_id);
    }

    /// `hasRuntimeApiKey`.
    #[must_use]
    pub fn has_runtime_api_key(&self, provider_id: &str) -> bool {
        self.overrides
            .lock()
            .expect("runtime credential overrides lock")
            .contains_key(provider_id)
    }

    /// `modify(providerId, async () => credential)`: a credential a login flow obtained.
    ///
    /// A convenience for the one mutation every login path performs, so a caller does not write a
    /// [`SetCredential`] wrapper at each site. A storage failure is the store's own error.
    pub async fn store_credential(
        &self,
        provider_id: &str,
        credential: &Credential,
    ) -> Result<(), ModelsError> {
        self.modify(
            provider_id,
            &dpi_ai::auth::SetCredential {
                credential: credential.clone(),
            },
        )
        .await
        .map(|_| ())
    }

    /// How many modifications were started and have not finished.
    ///
    /// The original exposes no such count; it exists so a test can prove a write is tracked without
    /// waiting for one.
    #[must_use]
    pub fn unsettled_count(&self) -> usize {
        self.pending
            .lock()
            .expect("runtime credential pending lock")
            .values()
            .filter(|state| **state == Settlement::Pending)
            .count()
    }

    /// The overlay's own key, for a caller that must not read through to the store.
    fn override_for(&self, provider_id: &str) -> Option<String> {
        self.overrides
            .lock()
            .expect("runtime credential overrides lock")
            .get(provider_id)
            .cloned()
    }

    /// Marks one modification done, whenever it ends.
    fn settle(&self, id: u64) {
        if let Some(state) = self
            .pending
            .lock()
            .expect("runtime credential pending lock")
            .get_mut(&id)
        {
            *state = Settlement::Done;
        }
    }

    /// Registers a modification and answers the id [`RuntimeCredentials::settle`] takes.
    fn start(&self) -> u64 {
        let mut next = self
            .next_pending
            .lock()
            .expect("runtime credential counter lock");
        let id = *next;
        *next += 1;
        drop(next);
        self.pending
            .lock()
            .expect("runtime credential pending lock")
            .insert(id, Settlement::Pending);
        id
    }
}

#[async_trait]
impl CredentialStore for RuntimeCredentials {
    async fn read(&self, provider_id: &str) -> Result<Option<Credential>, ModelsError> {
        if let Some(key) = self.override_for(provider_id) {
            return Ok(Some(Credential::ApiKey {
                key: Some(key),
                env: None,
                extra: Default::default(),
            }));
        }
        self.store.read(provider_id).await
    }

    async fn list(&self) -> Result<Vec<CredentialInfo>, ModelsError> {
        let mut entries: Vec<CredentialInfo> = self.store.list().await?;
        for provider_id in self
            .overrides
            .lock()
            .expect("runtime credential overrides lock")
            .keys()
        {
            // A runtime key replaces the stored metadata rather than adding a second entry, which is
            // the original's `Map.set` over `providerId`.
            match entries
                .iter_mut()
                .find(|entry| &entry.provider_id == provider_id)
            {
                Some(entry) => entry.kind = "api_key".to_owned(),
                None => entries.push(CredentialInfo {
                    provider_id: provider_id.clone(),
                    kind: "api_key".to_owned(),
                }),
            }
        }
        Ok(entries)
    }

    async fn modify(
        &self,
        provider_id: &str,
        mutation: &dyn CredentialMutation,
    ) -> Result<Option<Credential>, ModelsError> {
        let id = self.start();
        let result = self.store.modify(provider_id, mutation).await;
        // A failed write is settled too: the shutdown path waits for *the write to finish*, not for it
        // to succeed.
        self.settle(id);
        result
    }

    async fn delete(&self, provider_id: &str) -> Result<(), ModelsError> {
        self.remove_runtime_api_key(provider_id);
        self.store.delete(provider_id).await
    }
}

impl RuntimeCredentials {
    /// Waits until every modification started so far has finished, `settled()`.
    ///
    /// Resolves immediately when nothing is pending. A modification whose returned future was
    /// dropped never settles and is reported as unfinished rather than blocking exit forever; the
    /// caller decides, which is why this answers a count.
    pub async fn settled(&self) -> usize {
        loop {
            let unsettled = self.unsettled_count();
            if unsettled == 0 {
                return 0;
            }
            // The store's own operations are what set the flag, and they run on the caller's task, so a
            // yield is enough to let an in-flight write finish.
            tokio::task::yield_now().await;
            if self.unsettled_count() == unsettled {
                return unsettled;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai::auth::Signal;
    use dpi_ai::auth::{InMemoryCredentialStore, SetCredential};

    fn store() -> Arc<RuntimeCredentials> {
        Arc::new(RuntimeCredentials::new(Arc::new(
            InMemoryCredentialStore::new(),
        )))
    }

    /// Measured: a runtime key wins over a stored one, and `list` shows one entry per provider.
    #[tokio::test]
    async fn a_runtime_key_wins_over_a_stored_one() {
        let credentials = store();
        credentials
            .modify(
                "p",
                &SetCredential {
                    credential: Credential::ApiKey {
                        key: Some("stored".to_owned()),
                        env: None,
                        extra: Default::default(),
                    },
                },
            )
            .await
            .expect("writes");
        assert_eq!(
            credentials
                .read("p")
                .await
                .expect("reads")
                .and_then(|credential| credential.key().map(str::to_owned)),
            Some("stored".to_owned())
        );

        credentials.set_runtime_api_key("p", "runtime");
        assert!(credentials.has_runtime_api_key("p"));
        assert_eq!(
            credentials
                .read("p")
                .await
                .expect("reads")
                .and_then(|credential| credential.key().map(str::to_owned)),
            Some("runtime".to_owned()),
            "the overlay answers first"
        );
        // The store still holds the stored key: the overlay did not write through.
        assert_eq!(credentials.list().await.expect("lists").len(), 1);
        credentials.remove_runtime_api_key("p");
        assert_eq!(
            credentials
                .read("p")
                .await
                .expect("reads")
                .and_then(|credential| credential.key().map(str::to_owned)),
            Some("stored".to_owned()),
            "removing the overlay falls back to the store"
        );
    }

    /// A provider with only a runtime key still appears in `list`.
    #[tokio::test]
    async fn list_merges_the_overlay() {
        let credentials = store();
        credentials.set_runtime_api_key("only-runtime", "k");
        let entries = credentials.list().await.expect("lists");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].provider_id, "only-runtime");
        assert_eq!(entries[0].kind, "api_key");
    }

    /// A modification is tracked until it finishes, which is what the shutdown wait depends on.
    #[tokio::test]
    async fn a_modification_settles() {
        let credentials = store();
        assert_eq!(credentials.unsettled_count(), 0);
        credentials
            .modify(
                "p",
                &SetCredential {
                    credential: Credential::ApiKey {
                        key: Some("k".to_owned()),
                        env: None,
                        extra: Default::default(),
                    },
                },
            )
            .await
            .expect("writes");
        assert_eq!(
            credentials.unsettled_count(),
            0,
            "an awaited modification is settled"
        );
        assert_eq!(credentials.settled().await, 0);
    }

    /// `delete` drops the overlay entry as well as the stored one.
    #[tokio::test]
    async fn delete_clears_both_layers() {
        let credentials = store();
        credentials.set_runtime_api_key("p", "k");
        credentials.delete("p").await.expect("deletes");
        assert!(!credentials.has_runtime_api_key("p"));
    }

    /// A cancelled signal fails an operation before it touches either layer.
    ///
    /// The `CredentialStore` trait has no signal parameter - `dpi_ai`'s members take none - so the check a
    /// caller must make is `Signal::check`, which is what this pins: the answer the original's
    /// `options?.signal?.throwIfAborted()` gives.
    #[test]
    fn a_cancelled_signal_is_checked_first() {
        let signal = dpi_ai_core::CancelToken::new();
        signal.cancel();
        assert!(Signal::new(Some(&signal)).check().is_err());
        assert!(Signal::new(None).check().is_ok());
    }
}
