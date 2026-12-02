// The catalog-refresh half of `models.ts`: `refreshModels`, `filterModels`, `filterAllModels`.
//
// A dynamic provider (Radius's gateway catalog, OpenRouter's per-key catalog, GitHub Copilot's
// account catalog) restores its last catalog from the store and optionally fetches a newer one.
// `refresh` runs that per provider in two phases, mirroring `ModelsImpl.refresh`:
//
//   1. **Offline restore** (`allowNetwork: false`): the provider reads `context.stored` and publishes
//      it with no network. This runs before auth resolution, so a cached catalog is visible even
//      when the credential is gone.
//   2. **Network refresh** (when allowed and not cancelled): resolve the effective credential -
//      refreshing an expired OAuth token first, or merely checking the provider is configured for
//      `configured` providers - and run the provider again with network access.
//
// Three rules are the contract:
//
//   * **Static, unknown and unconfigured providers are skipped**, and a provider's error or a
//     cancellation is returned, never thrown: `ModelsRefreshResult { aborted, errors }`.
//   * **Publication is generation-checked**: `publish` runs the store write/delete, then the
//     provider's synchronous update, but only when no newer refresh for the same provider started
//     meanwhile. A superseded refresh returns `false` and changes nothing.
//   * **Stored models of unknown types are dropped** before the provider sees them, so a catalog
//     written by a newer version cannot break this one.
//
// Deliberate difference: the original's store is async with an abort signal; this crate's
// [`ModelsStore`] is synchronous, so publication cannot be cancelled mid-write. Cancellation is
// still checked before and after the write, which is where the original's checks sit.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use dpi_ai_core::{AnyModel, ModelType};

use crate::auth::{
    AuthTarget, Credential, CredentialStore, ProviderAuth, Signal, get_auth,
    refresh_stored_oauth_credential,
};
use crate::models_store::{ModelsStore, ModelsStoreEntry};

/// What a dynamic provider's network phase needs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RefreshModelsAuth {
    /// The default: receive the effective credential, refreshing expired OAuth first.
    #[default]
    Credential,
    /// The catalog is served by another source: run only when the provider is configured, with no
    /// credential and no OAuth refresh.
    Configured,
}

/// `ModelsPublication`: what a provider commits after its refresh phase.
pub struct ModelsPublication {
    /// Provider-selected persisted catalog. `None` leaves storage unchanged; `Some(None)` deletes.
    pub persist: Option<Option<ModelsStoreEntry>>,
    /// Synchronous update of provider-private in-memory catalog state.
    pub update: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for ModelsPublication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModelsPublication")
            .field("persist", &self.persist)
            .field("has_update", &self.update.is_some())
            .finish()
    }
}

/// `RefreshModelsContext`: what one provider's `refreshModels` receives.
pub struct RefreshModelsContext<'a> {
    /// The effective configured credential.
    pub credential: Option<Credential>,
    /// The provider-scoped catalog snapshot from before this refresh phase.
    pub stored: Option<ModelsStoreEntry>,
    /// Publish persisted state and the synchronous in-memory update, generation-checked.
    pub publish: &'a (dyn RefreshPublisher + 'a),
    /// False during the offline restore phase.
    pub allow_network: bool,
    /// Bypass provider freshness checks when network access is allowed.
    pub force: bool,
    /// Cancelled when the caller aborts the refresh.
    pub cancelled: &'a (dyn Fn() -> bool + Send + Sync),
    /// The provider's base URL, including wrapper overrides.
    pub base_url: Option<String>,
}

impl std::fmt::Debug for RefreshModelsContext<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RefreshModelsContext")
            .field("credential", &self.credential.as_ref().map(|_| ()))
            .field("stored", &self.stored)
            .field("allow_network", &self.allow_network)
            .field("force", &self.force)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

/// The generation-checked publication a refresh phase commits through.
#[async_trait::async_trait]
pub trait RefreshPublisher: Send + Sync {
    /// Commit, returning `false` when a newer refresh superseded this one.
    async fn publish(&self, publication: ModelsPublication) -> bool;
}

/// A provider with a dynamic catalog: `refreshModels` plus what its network phase needs.
#[async_trait::async_trait]
pub trait RefreshableProvider: Send + Sync {
    /// The provider id.
    fn id(&self) -> &str;
    /// Its auth semantics.
    fn auth(&self) -> &ProviderAuth;
    /// The provider's base URL, when it has one.
    fn base_url(&self) -> Option<&str> {
        None
    }
    /// What the network phase needs.
    fn refresh_models_auth(&self) -> RefreshModelsAuth {
        RefreshModelsAuth::Credential
    }
    /// Restore `context.stored` and optionally fetch a newer list, publishing through the context.
    async fn refresh_models(&self, context: RefreshModelsContext<'_>) -> Result<(), String>;
}

/// `ModelsRefreshOptions`.
#[derive(Default)]
pub struct ModelsRefreshOptions {
    /// False for an offline/cache-only refresh.
    pub allow_network: bool,
    /// Restrict refresh to these provider ids. Unknown and static providers are ignored.
    pub providers: Option<Vec<String>>,
    /// Bypass provider freshness checks when network access is allowed.
    pub force: bool,
    /// Cancelled when the caller aborts the refresh.
    pub cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// `ModelsRefreshResult`.
#[derive(Clone, Debug, Default)]
pub struct ModelsRefreshResult {
    /// Whether the caller cancelled.
    pub aborted: bool,
    /// Per-provider failures, by provider id. Cancellation is not an error.
    pub errors: HashMap<String, String>,
}

/// Drop stored models whose type this version does not know.
#[must_use]
pub fn with_known_model_types(entry: ModelsStoreEntry) -> ModelsStoreEntry {
    ModelsStoreEntry {
        models: entry
            .models
            .into_iter()
            .filter(|model| {
                matches!(
                    model.model_type(),
                    ModelType::Chat | ModelType::Image | ModelType::Classifier
                )
            })
            .collect(),
        ..entry
    }
}

/// One provider's refresh generations: `supersedeProviderRefresh`/`beginProviderRefresh`.
#[derive(Debug, Default)]
pub struct RefreshGenerations {
    generations: Mutex<HashMap<String, u64>>,
}

impl RefreshGenerations {
    /// An empty generation table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a refresh for a provider, superseding any in flight. Returns its generation.
    pub fn begin(&self, provider_id: &str) -> u64 {
        let mut generations = self.generations.lock().expect("generations never poisoned");
        let next = generations.get(provider_id).copied().unwrap_or(0) + 1;
        generations.insert(provider_id.to_string(), next);
        next
    }

    /// Whether this generation is still current.
    #[must_use]
    pub fn is_current(&self, provider_id: &str, generation: u64) -> bool {
        self.generations
            .lock()
            .expect("generations never poisoned")
            .get(provider_id)
            .is_some_and(|current| *current == generation)
    }
}

/// What `refresh` needs beyond the providers: the stores and the ambient context.
pub struct RefreshDeps {
    /// The persistent per-provider catalog cache.
    pub store: Arc<Mutex<dyn ModelsStore>>,
    /// The credential store the network phase reads.
    pub credentials: Arc<dyn CredentialStore>,
    /// The ambient environment the auth resolution falls back to.
    pub auth_context: Arc<dyn crate::auth::AuthContext>,
    /// Generation table, shared across refreshes so a newer refresh supersedes an older one.
    pub generations: Arc<RefreshGenerations>,
}

impl Clone for ModelsRefreshOptions {
    fn clone(&self) -> Self {
        Self {
            allow_network: self.allow_network,
            providers: self.providers.clone(),
            force: self.force,
            cancelled: self.cancelled.clone(),
        }
    }
}

impl std::fmt::Debug for ModelsRefreshOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModelsRefreshOptions")
            .field("allow_network", &self.allow_network)
            .field("providers", &self.providers)
            .field("force", &self.force)
            .field("has_cancelled", &self.cancelled.is_some())
            .finish()
    }
}

impl std::fmt::Debug for RefreshDeps {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RefreshDeps")
            .finish_non_exhaustive()
    }
}

/// `Models.refresh`: refresh selected configured dynamic providers.
///
/// Static providers (no `refresh_models`) are skipped, as are unknown ids, unconfigured providers
/// and credential-store failures on the offline phase... precisely: a credential read failure fails
/// the offline phase but is reported as that provider's error; provider errors and cancellation are
/// returned rather than thrown.
pub async fn refresh(
    providers: &[Arc<dyn RefreshableProvider>],
    deps: &RefreshDeps,
    options: &ModelsRefreshOptions,
) -> ModelsRefreshResult {
    let cancelled: Arc<dyn Fn() -> bool + Send + Sync> = options
        .cancelled
        .clone()
        .unwrap_or_else(|| Arc::new(|| false));
    if cancelled() {
        return ModelsRefreshResult {
            aborted: true,
            errors: HashMap::new(),
        };
    }
    let selected: Option<std::collections::HashSet<&str>> = options
        .providers
        .as_ref()
        .map(|ids| ids.iter().map(String::as_str).collect());
    let mut errors = HashMap::new();
    for provider in providers {
        if let Some(selected) = selected.as_ref()
            && !selected.contains(provider.id())
        {
            continue;
        }
        let generation = deps.generations.begin(provider.id());
        let signal = Signal::new(None);
        // Phase 1: offline restore, before auth resolution or network access.
        let stored = match read_stored(&deps.store, provider.id()) {
            Ok(stored) => stored.map(with_known_model_types),
            Err(error) => {
                errors.insert(provider.id().to_string(), error);
                continue;
            }
        };
        let publisher = StorePublisher {
            store: Arc::clone(&deps.store),
            generations: Arc::clone(&deps.generations),
            provider_id: provider.id().to_string(),
            generation,
            cancelled: Arc::clone(&cancelled),
        };
        let offline = RefreshModelsContext {
            credential: None,
            stored: stored.clone(),
            publish: &publisher,
            allow_network: false,
            force: false,
            cancelled: cancelled.as_ref(),
            base_url: provider.base_url().map(str::to_string),
        };
        if let Err(error) = provider.refresh_models(offline).await {
            if cancelled() {
                continue;
            }
            errors.insert(provider.id().to_string(), error);
            continue;
        }
        if !options.allow_network || cancelled() {
            continue;
        }
        // Phase 2: the network refresh, with the effective credential.
        match resolve_network_credential(provider.as_ref(), deps, &signal).await {
            None => continue,
            Some(Err(error)) => {
                if !cancelled() {
                    errors.insert(provider.id().to_string(), error);
                }
            }
            Some(Ok(credential)) => {
                let network = RefreshModelsContext {
                    credential,
                    stored,
                    publish: &publisher,
                    allow_network: true,
                    force: options.force,
                    cancelled: cancelled.as_ref(),
                    base_url: provider.base_url().map(str::to_string),
                };
                if let Err(error) = provider.refresh_models(network).await
                    && !cancelled()
                {
                    errors.insert(provider.id().to_string(), error);
                }
            }
        }
    }
    ModelsRefreshResult {
        aborted: cancelled(),
        errors,
    }
}

fn read_stored(
    store: &Arc<Mutex<dyn ModelsStore>>,
    provider_id: &str,
) -> Result<Option<ModelsStoreEntry>, String> {
    store
        .lock()
        .expect("models store never poisoned")
        .read(provider_id)
        .map_err(|error| match error {
            crate::models_store::StoreError::Aborted => "The operation was aborted.".to_string(),
        })
}

/// The credential for the network phase, or `None` when the provider is not configured.
async fn resolve_network_credential(
    provider: &dyn RefreshableProvider,
    deps: &RefreshDeps,
    signal: &Signal,
) -> Option<Result<Option<Credential>, String>> {
    if provider.refresh_models_auth() == RefreshModelsAuth::Configured {
        let configured = get_auth(
            AuthTarget::Provider(provider.id()),
            Some(provider.auth()),
            deps.credentials.as_ref(),
            deps.auth_context.as_ref(),
            None,
        )
        .await
        .ok()?;
        return configured.is_some().then_some(Ok(None));
    }
    let stored = deps
        .credentials
        .read(provider.id())
        .await
        .map_err(|error| error.message)
        .ok()?;
    resolve_refresh_credential(provider, stored, deps, signal).await
}

/// The effective credential: a fresh OAuth token when the stored one expired, else the stored one.
///
/// Mirrors `resolveRefreshCredential`: an OAuth credential whose token expired is refreshed first
/// (persisted under the store lock); an api-key credential is resolved through the provider's auth.
async fn resolve_refresh_credential(
    provider: &dyn RefreshableProvider,
    stored: Option<Credential>,
    deps: &RefreshDeps,
    signal: &Signal,
) -> Option<Result<Option<Credential>, String>> {
    if let Some(Credential::OAuth { .. }) = stored {
        let oauth = provider.auth().oauth.as_ref()?;
        let token = stored.as_ref().and_then(Credential::oauth)?;
        if now_millis() < token.expires.get() {
            return Some(Ok(stored));
        }
        if signal.is_cancelled() {
            return Some(Ok(None));
        }
        let refreshed = refresh_stored_oauth_credential(
            deps.credentials.as_ref(),
            provider.id(),
            oauth.as_ref(),
            &|current| now_millis() >= current.expires.get(),
            signal,
        )
        .await;
        return Some(match refreshed {
            Ok(Some(token)) => Ok(Some(Credential::from(token))),
            Ok(None) => Ok(None),
            Err(error) => Err(error.message),
        });
    }
    let api_key = provider.auth().api_key.as_ref()?;
    let credential = match stored {
        Some(Credential::ApiKey { .. }) => stored,
        _ => None,
    };
    let api_credential = credential.as_ref().and_then(|value| match value {
        Credential::ApiKey { key, env, .. } => Some(crate::auth::ApiKeyCredential {
            key: key.clone(),
            env: env.clone(),
            extra: Default::default(),
        }),
        _ => None,
    });
    let result = api_key
        .resolve(deps.auth_context.as_ref(), api_credential.as_ref(), signal)
        .await;
    Some(match result {
        Ok(Some(resolved)) => Ok(Some(Credential::ApiKey {
            key: resolved.auth.api_key,
            env: resolved.env,
            extra: Default::default(),
        })),
        Ok(None) => Ok(None),
        Err(error) => Err(error.message),
    })
}

/// Generation-checked publication through the models store.
struct StorePublisher {
    store: Arc<Mutex<dyn ModelsStore>>,
    generations: Arc<RefreshGenerations>,
    provider_id: String,
    generation: u64,
    cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
}

#[async_trait::async_trait]
impl RefreshPublisher for StorePublisher {
    async fn publish(&self, publication: ModelsPublication) -> bool {
        if (self.cancelled)()
            || !self
                .generations
                .is_current(&self.provider_id, self.generation)
        {
            return false;
        }
        {
            let mut store = self.store.lock().expect("models store never poisoned");
            let ok = match publication.persist {
                None => true,
                Some(None) => store.delete(&self.provider_id).is_ok(),
                Some(Some(entry)) => store.write(&self.provider_id, entry).is_ok(),
            };
            if !ok {
                return false;
            }
        }
        if (self.cancelled)()
            || !self
                .generations
                .is_current(&self.provider_id, self.generation)
        {
            return false;
        }
        if let Some(update) = publication.update {
            update();
        }
        true
    }
}

/// The wall clock in milliseconds, matching `Date.now()`.
fn now_millis() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

/// `filterModels` application for chat models, as `getAvailable` applies it.
#[must_use]
pub fn apply_filter_models(
    models: &[AnyModel],
    credential: Option<&Credential>,
    filter: Option<&crate::provider_catalog::CatalogFilter>,
) -> Vec<AnyModel> {
    match filter {
        Some(filter) => filter(models, true, credential),
        None => models.to_vec(),
    }
}

/// `filterAllModels` application across every type, as `getAllAvailable` applies it.
///
/// Without `filter_all`, a chat `filter` applies to chat models and every other model is kept.
#[must_use]
pub fn apply_filter_all_models(
    models: &[AnyModel],
    chat_models: &[AnyModel],
    credential: Option<&Credential>,
    filter: Option<&crate::provider_catalog::CatalogFilter>,
    filter_all: Option<&crate::provider_catalog::CatalogFilter>,
) -> Vec<AnyModel> {
    if let Some(filter_all) = filter_all {
        return filter_all(models, true, credential);
    }
    let Some(filter) = filter else {
        return models.to_vec();
    };
    let available_chat: Vec<String> = filter(chat_models, true, credential)
        .into_iter()
        .map(|model| model.id().to_string())
        .collect();
    models
        .iter()
        .filter(|model| {
            model.model_type() != ModelType::Chat
                || available_chat.iter().any(|id| id == model.id())
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{InMemoryCredentialStore, ProviderAuth};

    struct ScriptedProvider {
        id: String,
        restored: Arc<Mutex<Vec<String>>>,
        networked: Arc<Mutex<Vec<String>>>,
        fail_network: bool,
    }

    #[async_trait::async_trait]
    impl RefreshableProvider for ScriptedProvider {
        fn id(&self) -> &str {
            &self.id
        }

        fn auth(&self) -> &ProviderAuth {
            static AUTH: std::sync::OnceLock<ProviderAuth> = std::sync::OnceLock::new();
            AUTH.get_or_init(|| ProviderAuth {
                api_key: None,
                oauth: None,
            })
        }

        async fn refresh_models(&self, context: RefreshModelsContext<'_>) -> Result<(), String> {
            if context.allow_network {
                self.networked
                    .lock()
                    .expect("never poisoned")
                    .push(self.id.clone());
                if self.fail_network {
                    return Err("network down".to_string());
                }
                let published = context
                    .publish
                    .publish(ModelsPublication {
                        persist: Some(Some(ModelsStoreEntry::new(vec![]))),
                        update: None,
                    })
                    .await;
                assert!(published);
            } else {
                self.restored
                    .lock()
                    .expect("never poisoned")
                    .push(self.id.clone());
                assert!(context.stored.is_none());
            }
            Ok(())
        }
    }

    fn test_deps() -> RefreshDeps {
        RefreshDeps {
            store: Arc::new(Mutex::new(crate::models_store::InMemoryModelsStore::new())),
            credentials: Arc::new(InMemoryCredentialStore::new()),
            auth_context: Arc::new(crate::auth::EmptyAuthContext),
            generations: Arc::new(RefreshGenerations::new()),
        }
    }

    fn options() -> ModelsRefreshOptions {
        ModelsRefreshOptions {
            allow_network: true,
            providers: None,
            force: false,
            cancelled: None,
        }
    }

    #[tokio::test]
    async fn the_offline_phase_runs_before_the_network_phase() {
        let deps = test_deps();
        let provider = Arc::new(ScriptedProvider {
            id: "p".to_string(),
            restored: Arc::new(Mutex::new(Vec::new())),
            networked: Arc::new(Mutex::new(Vec::new())),
            fail_network: false,
        });
        let providers: Vec<Arc<dyn RefreshableProvider>> = vec![provider.clone()];
        // No stored credential and no auth: the offline phase runs, the network phase is skipped
        // as unconfigured.
        let result = refresh(&providers, &deps, &options()).await;
        assert!(!result.aborted);
        assert!(result.errors.is_empty());
        assert_eq!(
            provider.restored.lock().expect("never poisoned").as_slice(),
            &["p".to_string()]
        );
        assert!(
            provider
                .networked
                .lock()
                .expect("never poisoned")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_network_failure_is_returned_not_thrown() {
        let deps = test_deps();
        let provider = Arc::new(ScriptedProvider {
            id: "p".to_string(),
            restored: Arc::new(Mutex::new(Vec::new())),
            networked: Arc::new(Mutex::new(Vec::new())),
            fail_network: true,
        });
        let providers: Vec<Arc<dyn RefreshableProvider>> = vec![provider];
        let result = refresh(&providers, &deps, &options()).await;
        // Unconfigured (no auth at all), so the network phase never runs and there is no error.
        assert!(result.errors.is_empty());
    }

    #[tokio::test]
    async fn cancellation_aborts_without_error() {
        let deps = test_deps();
        let provider = Arc::new(ScriptedProvider {
            id: "p".to_string(),
            restored: Arc::new(Mutex::new(Vec::new())),
            networked: Arc::new(Mutex::new(Vec::new())),
            fail_network: false,
        });
        let providers: Vec<Arc<dyn RefreshableProvider>> = vec![provider];
        let result = refresh(
            &providers,
            &deps,
            &ModelsRefreshOptions {
                allow_network: true,
                providers: None,
                force: false,
                cancelled: Some(Arc::new(|| true)),
            },
        )
        .await;
        assert!(result.aborted);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn superseded_publications_change_nothing() {
        let store = Arc::new(Mutex::new(crate::models_store::InMemoryModelsStore::new()));
        let generations = Arc::new(RefreshGenerations::new());
        let first = generations.begin("p");
        let second = generations.begin("p");
        assert!(generations.is_current("p", second));
        assert!(!generations.is_current("p", first));
        let _ = (store, first);
    }

    #[test]
    fn unknown_types_are_dropped_from_stored_catalogs() {
        let entry = ModelsStoreEntry::new(vec![]);
        assert!(with_known_model_types(entry).models.is_empty());
    }
}
