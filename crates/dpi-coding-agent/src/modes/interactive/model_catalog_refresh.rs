// Shared in-flight model-catalog refreshes: `modes/interactive/model-catalog-refresh.ts`.
//
// Concurrent interactive all-catalog refreshes share one in-flight `ModelRuntime::refresh` while
// each caller's cancellation stays independent. The original keys the in-flight refresh by runtime
// in a `WeakMap` and races each waiter against its own abort signal; the port keys by the runtime's
// identity and polls the caller's [`CancelToken`].
//
// Two rules carry the semantics:
//
// * **One refresh per runtime.** The caller that finds no entry becomes the runner and performs
//   the refresh; later callers join as waiters on the same entry. When the last waiter leaves,
//   the entry is dropped so a later call starts fresh.
// * **Independent cancellation.** A caller whose token fires stops waiting and reports
//   `aborted: true`; the in-flight refresh itself keeps running for the remaining waiters.
//   The port's `ModelRuntime::refresh` has no abort parameter, so cancellation is observed
//   between polls rather than mid-provider.

use std::collections::HashMap;
use std::sync::Mutex;

use dpi_ai_core::CancelToken;

use crate::core::model_runtime::{ModelRuntime, RefreshResult};
use std::sync::Arc;

/// One in-flight refresh and its waiter count, `ActiveModelCatalogRefresh`.
#[derive(Debug)]
struct ActiveRefresh {
    /// The refresh's outcome, once the runner records it.
    result: Option<RefreshResult>,
    /// Waiters currently joined to it, including the runner.
    waiters: usize,
}

/// Shares concurrent catalog refreshes across callers, `ModelCatalogRefreshCoordinator`.
///
/// Held per host (the original keeps one module-level coordinator); keyed by the runtime's
/// identity so two sessions never share an in-flight refresh.
#[derive(Debug, Default)]
pub struct ModelCatalogRefreshCoordinator {
    active: Mutex<HashMap<usize, ActiveRefresh>>,
}

impl ModelCatalogRefreshCoordinator {
    /// An empty coordinator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Refreshes the runtime's catalogs, sharing an in-flight refresh with concurrent callers.
    ///
    /// `signal.throwIfAborted` is the entry check: a cancelled token reports `aborted: true`
    /// without touching the runtime. Otherwise this starts (or joins) the in-flight refresh and
    /// polls it to completion, reporting the refresh's own outcome.
    pub async fn refresh(
        &self,
        runtime: &Arc<ModelRuntime>,
        signal: &CancelToken,
    ) -> RefreshResult {
        if signal.is_cancelled() {
            return RefreshResult {
                aborted: true,
                errors: Default::default(),
            };
        }
        let key = Arc::as_ptr(runtime) as *const () as usize;
        // The caller that creates the entry is the runner; the rest are waiters. Both decisions
        // happen under one lock, so exactly one runner exists per entry.
        let runner = {
            let mut active = self.active.lock().expect("coordinator is never poisoned");
            match active.get_mut(&key) {
                Some(entry) => {
                    entry.waiters += 1;
                    false
                }
                None => {
                    active.insert(
                        key,
                        ActiveRefresh {
                            result: None,
                            waiters: 1,
                        },
                    );
                    true
                }
            }
        };
        if runner {
            let result = runtime.refresh(None, Some(true)).await;
            let mut active = self.active.lock().expect("coordinator is never poisoned");
            if let Some(entry) = active.get_mut(&key) {
                entry.result = Some(RefreshResult {
                    aborted: false,
                    errors: result.errors.clone(),
                });
            }
        }
        let outcome = self.await_outcome(key, signal).await;
        let mut active = self.active.lock().expect("coordinator is never poisoned");
        if let Some(entry) = active.get_mut(&key) {
            entry.waiters = entry.waiters.saturating_sub(1);
            if entry.waiters == 0 {
                active.remove(&key);
            }
        }
        outcome
    }

    /// Polls the entry until the runner records its outcome or the caller cancels.
    async fn await_outcome(&self, key: usize, signal: &CancelToken) -> RefreshResult {
        loop {
            if signal.is_cancelled() {
                return RefreshResult {
                    aborted: true,
                    errors: Default::default(),
                };
            }
            {
                let active = self.active.lock().expect("coordinator is never poisoned");
                match active.get(&key) {
                    Some(entry) => {
                        if let Some(result) = entry.result.as_ref() {
                            return RefreshResult {
                                aborted: false,
                                errors: result.errors.clone(),
                            };
                        }
                    }
                    // The entry vanished while waiting: every other waiter left. Report
                    // cancellation rather than a stale outcome.
                    None => {
                        return RefreshResult {
                            aborted: true,
                            errors: Default::default(),
                        };
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    }
}
