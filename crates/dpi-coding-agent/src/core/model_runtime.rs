// The configured provider registry: `core/model-runtime.ts`.
//
// `ModelRuntime` is what every other layer talks to instead of `dpi-ai`'s `Models` facade. It owns five
// things at once - the provider table, the `models.json` overlay, the virtual models, the credential
// overlay and a cached snapshot of what a user may select - and almost every rule in it is small and
// easy to get wrong. The ones this file is built around, each stated again at its call site:
//
//   * **Provider ids are a union of five sources**: built-ins, native (compiled) extension providers,
//     `models.json` providers, extension registrations and virtual models. A rebuild recomposes every
//     one, and installing replaces by id, so the listing is stable across a refresh.
//   * **A provider with no overlay is used untouched.** Copying a built-in to overlay nothing would be
//     a second implementation of its auth and stream behaviour, so the original returns the built-in
//     itself and so does this.
//   * **A composition failure is kept, not thrown.** `get_error` renders `Provider "id": message` per
//     failure, joined by a blank line, because the CLI prints that text and keeps running.
//   * **Auth status has a precedence order** and one case that reads wrong: a stored credential that
//     does not resolve is `configured: false` with source `stored`, so a UI can tell "no credential"
//     from "a credential that fails".
//   * **A virtual model routes; it never reaches a provider.** Routing's three refusals name the virtual
//     model and what was wrong with the route, because the text reaches the user.
//   * **A credential operation that commits but fails to synchronize** is a
//     [`CredentialSynchronizationError`]: reporting a plain failure would make a caller retry a login
//     that already happened.
//
// ## What is a seam, and why
//
// Three collaborators live in their own modules - `core/provider-composer.rs` (merging `models.json`
// and extension registrations into a provider), `core/remote-catalog-provider.rs` (the remote-catalog
// decoration) and `core/virtual-models.rs` (`createVirtualModel`, `withVirtualModels`) - and each is a
// [`ProviderComposer`] member. `provider_composer::ConfigComposer` is the implementation both hosts
// pass: it composes. [`PassthroughComposer`] is what a caller gets when it supplies none: it
// reproduces the parts that are arithmetic on a provider - `withVirtualModels`' catalog rule, the
// configured-auth label, the configured-header merge - and **refuses** actual composition, because a
// silent pass-through would let a `models.json` provider compile with none of its configuration and
// fail at request time instead of registration.
//
// `core/auth-storage.ts` (the locked `auth.json`) is likewise the caller's; this takes any
// [`CredentialStore`] and wraps it in the runtime-key overlay.
//
// Measured against the original, and compared by `tests/coding_agent_runtime_chain.rs` against
// `tools/suites/coding_agent_runtime_chain.mjs`: `get_error`'s rendering, the `provider_ids` union order,
// `register_virtual_model`'s two refusals, `resolve_model`'s three, and
// `CredentialSynchronizationError`'s message.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dpi_ai::auth::{
    ApiKeyCredential, AuthCheck, AuthCheckType, AuthResolutionOverrides, AuthResult, AuthTarget,
    CredentialStore, EnvApiKeyAuth, ModelsError, ProviderAuth, Signal, get_auth, read_credential,
    resolve_provider_auth,
};
use dpi_ai::dispatch::merge_headers;
use dpi_ai::lazy::setup_error_message;
use dpi_ai::provider_registry::{
    ApiImplementations, CreateProviderOptions, Provider, ProviderStreams, StreamMember,
};
use dpi_ai_core::context::TranscriptContext;
use dpi_ai_core::{
    AnyModel, JsonObject, JsonValue, Model, ModelThinkingLevel, ModelType, ProviderEnv,
    ProviderHeaders, StopReason,
};

use crate::core::agent_session::seams::ModelRouteReason;
use crate::core::auth_storage::{FileAuthStorageBackend, LockResult};
use crate::core::models_store::{StoredModels, parse_models, stored_text};
use crate::core::remote_catalog_provider::{with_personalized_catalog, with_remote_catalog};
use crate::core::runtime_credentials::RuntimeCredentials;

/// The api id of a virtual catalog entry, `VIRTUAL_MODEL_API`. A request for it fails unless routed
/// first, which is why it is a constant and not a flag on the model.
pub const VIRTUAL_MODEL_API: &str = "pi-virtual";

/// The message a composition reports when the runtime was built without a composer.
///
/// Composition itself is ported (`core::provider_composer::ConfigComposer`); this is the refusal of
/// [`PassthroughComposer`], which a caller gets only by building [`ModelRuntime`] with
/// [`ModelRuntimeOptions::default`] - `composer: None` - rather than with `ConfigComposer::new()`. A
/// constant so the one string is findable and a test can compare it.
pub const COMPOSITION_UNAVAILABLE: &str =
    "provider composition needs a ProviderComposer and this runtime was built without one";

/// The message a `models.json` radius provider reports.
///
/// `configureRadiusProviders` builds it with `builtinProviderCatalog.radiusProvider`, which is `dpi-ai`'s
/// generated catalog and is not ported. A constant so the refusal is one string and a test can compare it.
pub const RADIUS_PROVIDER_UNAVAILABLE: &str =
    "a models.json radius provider needs the built-in `radius` provider";

/// `AuthStatus.source`: where a provider's credential comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthSource {
    /// A credential stored in `auth.json`.
    Stored,
    /// A key set by this process, from `--api-key`.
    Runtime,
    /// An environment variable or ambient credential.
    Environment,
    /// An extension registration's own key.
    Fallback,
    /// A literal key in `models.json`.
    ModelsJsonKey,
    /// A `!command` key in `models.json`.
    ModelsJsonCommand,
}

impl AuthSource {
    /// The label the original writes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            AuthSource::Stored => "stored",
            AuthSource::Runtime => "runtime",
            AuthSource::Environment => "environment",
            AuthSource::Fallback => "fallback",
            AuthSource::ModelsJsonKey => "models_json_key",
            AuthSource::ModelsJsonCommand => "models_json_command",
        }
    }
}

/// `AuthStatus`: whether a provider has auth, and where from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthStatus {
    /// Whether the provider is configured.
    pub configured: bool,
    /// Where the credential comes from.
    pub source: Option<AuthSource>,
    /// A hint, such as the environment variable names.
    pub label: Option<String>,
}

impl AuthStatus {
    /// `{ configured: false }`, the answer for a provider with no credential at all.
    #[must_use]
    pub fn unconfigured() -> Self {
        Self {
            configured: false,
            source: None,
            label: None,
        }
    }

    /// A configured status with its source.
    #[must_use]
    pub fn configured(source: AuthSource) -> Self {
        Self {
            configured: true,
            source: Some(source),
            label: None,
        }
    }
}

/// `CredentialSynchronizationOperation`: which credential write failed to take effect locally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialOperation {
    /// A login stored a credential.
    Login,
    /// A logout removed one.
    Logout,
    /// A runtime API key was set.
    SetRuntimeApiKey,
    /// A runtime API key was removed.
    RemoveRuntimeApiKey,
}

impl CredentialOperation {
    /// The operation's name, which the message embeds.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            CredentialOperation::Login => "login",
            CredentialOperation::Logout => "logout",
            CredentialOperation::SetRuntimeApiKey => "setRuntimeApiKey",
            CredentialOperation::RemoveRuntimeApiKey => "removeRuntimeApiKey",
        }
    }
}

/// `CredentialSynchronizationError`: the credential committed, but the local view did not catch up.
///
/// The distinction is why the type exists: a caller that read this as "the login failed" would ask the
/// user to log in again after a login that stored a working token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialSynchronizationError {
    /// The provider whose credential was written.
    pub provider_id: String,
    /// Which write it was.
    pub operation: CredentialOperation,
    /// Why the local view could not be refreshed.
    pub cause: String,
}

impl CredentialSynchronizationError {
    /// The message the original's constructor builds.
    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "Credential {} committed for {}, but local synchronization failed",
            self.operation.as_str(),
            self.provider_id
        )
    }
}

impl std::fmt::Display for CredentialSynchronizationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for CredentialSynchronizationError {}

/// `CreateModelRuntimeOptions`, with the defaults the original applies.
///
/// The credential store has no file-backed default here: this type takes a [`CredentialStore`]
/// rather than opening a path, so a caller that needs `auth.json` supplies one
/// (`core::auth_storage::AuthStorage`, as both hosts do) and reads `auth_path` to build it. The
/// default is the in-memory store, which keeps the runtime usable without a file.
pub struct ModelRuntimeOptions {
    /// Credential storage.
    pub credentials: Option<Arc<dyn CredentialStore>>,
    /// The `auth.json` path, which only a caller-supplied store can use.
    pub auth_path: Option<String>,
    /// `Some(None)` is the original's explicit `null`: no `models.json` at all.
    pub models_path: Option<Option<String>>,
    /// A caller-supplied catalog store, for the remote-catalog cache.
    pub models_store: Option<Arc<dyn CatalogStore>>,
    /// Where that store persists, when the default is used.
    pub models_store_path: Option<String>,
    /// Whether a refresh may reach the network. Default `false`.
    pub allow_model_network: bool,
    /// A timeout for the create-time network refresh.
    pub model_refresh_timeout_ms: Option<f64>,
    /// A base URL for remote catalogs.
    pub catalog_base_url: Option<String>,
    /// Cancellation for the initial refresh.
    pub signal: Option<dpi_ai_core::CancelToken>,
    /// Whether `create` refreshes catalogs and availability at all. Default `true`.
    pub refresh_on_create: bool,
}

impl Default for ModelRuntimeOptions {
    fn default() -> Self {
        Self {
            credentials: None,
            auth_path: None,
            models_path: None,
            models_store: None,
            models_store_path: None,
            allow_model_network: false,
            model_refresh_timeout_ms: None,
            catalog_base_url: None,
            signal: None,
            refresh_on_create: true,
        }
    }
}

impl std::fmt::Debug for ModelRuntimeOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModelRuntimeOptions")
            .field("auth_path", &self.auth_path)
            .field("models_path", &self.models_path)
            .field("allow_model_network", &self.allow_model_network)
            .field("refresh_on_create", &self.refresh_on_create)
            .finish_non_exhaustive()
    }
}

impl ModelRuntimeOptions {
    /// The `models.json` path this runtime will read, `undefined` when disabled.
    ///
    /// `modelsPath === null ? undefined : (modelsPath ?? join(agentDir, "models.json"))`. The default
    /// needs `agentDir`, so it is the argument rather than a field.
    #[must_use]
    pub fn resolved_models_path(&self, agent_dir: &str) -> Option<String> {
        match &self.models_path {
            None => Some(format!("{}/models.json", agent_dir.trim_end_matches('/'))),
            Some(None) => None,
            Some(Some(path)) => Some(path.clone()),
        }
    }

    /// The catalog store's default path, `join(dirname(modelsPath), "models-store.json")`, or `None`
    /// when there is no `models.json` path - which is also when the original picks the in-memory store.
    #[must_use]
    pub fn default_models_store_path(&self, agent_dir: &str) -> Option<String> {
        let models_path = self.resolved_models_path(agent_dir)?;
        let directory = match models_path.rfind('/') {
            Some(index) => models_path[..index].to_owned(),
            None => ".".to_owned(),
        };
        Some(format!("{directory}/models-store.json"))
    }

    /// Whether the create-time refresh reaches the network: not offline *and* asked for.
    #[must_use]
    pub fn refresh_from_network(&self, offline: bool) -> bool {
        !offline && self.allow_model_network
    }
}

/// The catalog store `ModelRuntime` persists remote catalogs in.
///
/// `core/models-store.ts` is ported as `core::models_store::FileModelsStore`; this trait is the
/// subset the runtime calls, so a caller supplies a store without the runtime owning the file
/// format.
pub trait CatalogStore: Send + Sync {
    /// The cached catalog for one provider.
    fn read(&self, provider_id: &str) -> Option<dpi_ai::models_store::ModelsStoreEntry>;

    /// Stores one provider's catalog.
    fn write(&self, provider_id: &str, entry: dpi_ai::models_store::ModelsStoreEntry);

    /// Drops one provider's catalog.
    fn delete(&self, provider_id: &str);
}

/// `InMemoryCodingAgentModelsStore`: the default catalog store.
#[derive(Debug, Default)]
pub struct InMemoryCatalogStore {
    entries: Mutex<BTreeMap<String, dpi_ai::models_store::ModelsStoreEntry>>,
}

impl InMemoryCatalogStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl CatalogStore for InMemoryCatalogStore {
    fn read(&self, provider_id: &str) -> Option<dpi_ai::models_store::ModelsStoreEntry> {
        self.entries
            .lock()
            .expect("catalog store lock")
            .get(provider_id)
            .cloned()
    }

    fn write(&self, provider_id: &str, entry: dpi_ai::models_store::ModelsStoreEntry) {
        self.entries
            .lock()
            .expect("catalog store lock")
            .insert(provider_id.to_owned(), entry);
    }

    fn delete(&self, provider_id: &str) {
        self.entries
            .lock()
            .expect("catalog store lock")
            .remove(provider_id);
    }
}

/// `FileModelsStore` behind the runtime's synchronous [`CatalogStore`] seam.
///
/// `core::models_store::FileModelsStore` is async because `dpi-ai`'s `ModelsStore` trait is, while
/// composing providers is synchronous. This adapter reads and writes the same document - the
/// `{ "<id>": entry }` map that module's `parse_models` and `stored_text` own - over
/// [`FileAuthStorageBackend`]'s synchronous lock, the lock `auth.json` uses, so a catalog write and a
/// credential write in two dpi processes cannot interleave on one directory. A read creates an empty
/// file when none exists, because the original's `withLock` does `ensureFileExists` first.
pub struct FileCatalogStore {
    storage: FileAuthStorageBackend,
    path: String,
    /// The document and the file revision it was read at, so the 43 per-provider reads of one
    /// rebuild are one read. `None` after a write, which makes the next read re-read the file - the
    /// rule `FileModelsStore` applies by leaving its revision unset.
    read_state: Mutex<Option<(Option<String>, StoredModels)>>,
}

impl FileCatalogStore {
    /// The store for `path`, normalized the way `auth.json`'s path is.
    #[must_use]
    pub fn new(path: &str) -> Self {
        let storage = FileAuthStorageBackend::new(path);
        let path = storage.auth_path().to_owned();
        Self {
            storage,
            path,
            read_state: Mutex::new(None),
        }
    }

    /// The file this store reads and writes.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// `readLatest`: the document, re-read only when the file changed.
    fn read_stored(&self) -> StoredModels {
        let revision = crate::utils::paths::get_file_revision(&self.path);
        {
            let state = self
                .read_state
                .lock()
                .expect("catalog store read state lock");
            if let Some((cached, data)) = state.as_ref()
                && revision.is_some()
                && *cached == revision
            {
                return data.clone();
            }
        }
        let data = self
            .storage
            .with_lock(&mut |content| {
                // A malformed file is an empty catalog rather than a failed read: the seam answers an
                // `Option`, and the original's read throws only where a caller reports the refresh.
                LockResult::unchanged(parse_models(content).unwrap_or_else(|_| StoredModels::new()))
            })
            .unwrap_or_else(|_| StoredModels::new());
        *self
            .read_state
            .lock()
            .expect("catalog store read state lock") = Some((revision, data.clone()));
        data
    }

    /// The document after an edit, written back under the lock.
    ///
    /// `with_lock` takes an `FnMut` because it may run its body once; the edit itself runs once, so it
    /// is held in an `Option` and taken inside, which lets a caller move an entry into it.
    fn edit(&self, edit: impl FnOnce(&mut StoredModels)) {
        let mut edit = Some(edit);
        let result = self.storage.with_lock(&mut |content| {
            let mut stored = parse_models(content).unwrap_or_else(|_| StoredModels::new());
            if let Some(edit) = edit.take() {
                edit(&mut stored);
            }
            match stored_text(&stored) {
                Ok(text) => LockResult {
                    result: (),
                    next: Some(text),
                },
                // A catalog that cannot be written stays as it is; the caller has no second answer.
                Err(_) => LockResult::unchanged(()),
            }
        });
        if result.is_ok() {
            *self
                .read_state
                .lock()
                .expect("catalog store read state lock") = None;
        }
    }
}

impl CatalogStore for FileCatalogStore {
    fn read(&self, provider_id: &str) -> Option<dpi_ai::models_store::ModelsStoreEntry> {
        self.read_stored().get(provider_id).cloned()
    }

    fn write(&self, provider_id: &str, entry: dpi_ai::models_store::ModelsStoreEntry) {
        self.edit(|stored| {
            stored.insert(provider_id, entry);
        });
    }

    fn delete(&self, provider_id: &str) {
        self.edit(|stored| {
            stored.remove(provider_id);
        });
    }
}

/// One routed request, `ModelRouteRequest`, in the members a router reads here.
#[derive(Clone, Debug)]
pub struct VirtualRouteRequest {
    /// The virtual model the user selected.
    pub model: Model,
    /// The level the user selected; its meaning is the router's.
    pub thinking_level: ModelThinkingLevel,
    /// Why the request is being routed.
    pub reason: ModelRouteReason,
    /// The model and level of the latest successful response.
    pub previous: Option<(Model, Option<ModelThinkingLevel>)>,
    /// For a retry: the physical model behind the failed response.
    pub failed: Option<Model>,
    /// The conversation the request carries.
    pub messages: Vec<dpi_ai_core::message::Message>,
}

/// One routing answer, `ModelRoute`.
#[derive(Clone, Debug)]
pub struct VirtualRoute {
    /// The physical model to ask.
    pub model: Model,
    /// The level to ask it at.
    pub thinking_level: ModelThinkingLevel,
    /// New router state to record, when the router advanced it.
    pub state: Option<JsonValue>,
}

/// A registered virtual model: its catalog entry and its router.
///
/// The entry is the caller's, because `createVirtualModel` lives in the unported `core/virtual-models.ts`.
/// What stays here is everything the runtime decides: the id conflict, the per-provider map, the routing
/// refusals and the clamp.
pub struct VirtualModelRegistration {
    /// The model id, which is also the conflict key.
    pub id: String,
    /// The catalog entry the provider lists.
    pub catalog_entry: Model,
    /// The router. Synchronous: the original also allows a promise, which would land with the module.
    pub route: Arc<dyn Fn(&VirtualRouteRequest) -> VirtualRoute + Send + Sync>,
}

impl std::fmt::Debug for VirtualModelRegistration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VirtualModelRegistration")
            .field("id", &self.id)
            .field("catalog_id", &self.catalog_entry.id)
            .finish_non_exhaustive()
    }
}

impl VirtualModelRegistration {
    /// A registration from its parts.
    #[must_use]
    pub fn new(
        catalog_entry: Model,
        route: impl Fn(&VirtualRouteRequest) -> VirtualRoute + Send + Sync + 'static,
    ) -> Self {
        Self {
            id: catalog_entry.id.clone(),
            catalog_entry,
            route: Arc::new(route),
        }
    }
}

/// The provider-composition seam: everything `core/provider-composer.ts` and `core/virtual-models.ts` do
/// for this module.
///
/// One trait rather than three because every member answers "this provider as the runtime should list it",
/// and a caller that supplies one supplies all of them from one place.
pub trait ProviderComposer: Send + Sync {
    /// `validateExtensionProvider`: refuse a registration before it is stored.
    fn validate(
        &self,
        provider_id: &str,
        base: Option<&Provider>,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
    ) -> Result<(), String>;

    /// `composeModelProvider`: the provider the runtime lists, with every overlay applied.
    fn compose(
        &self,
        provider_id: &str,
        base: Option<&Provider>,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
    ) -> Result<Provider, String>;

    /// `withVirtualModels`: the provider's catalog with the virtual models appended.
    fn with_virtual_models(
        &self,
        provider_id: &str,
        provider: Option<&Provider>,
        virtual_models: &[Model],
    ) -> Result<Provider, String>;

    /// `configuredRequestAuthStatus`: the status `models.json` or an extension states.
    fn configured_auth_status(
        &self,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
    ) -> Option<AuthStatus>;

    /// `resolveConfiguredModelHeaders`: the headers a model's configuration adds.
    fn configured_model_headers(
        &self,
        model: &AnyModel,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
        env: Option<&ProviderEnv>,
    ) -> Result<Option<ProviderHeaders>, String>;
}

/// A runtime with no composition available: exact for a provider with no overlay, a refusal otherwise.
///
/// The members implemented here are the ones that are arithmetic on a provider rather than a merge of
/// configuration documents, which is why they can be reproduced from the original exactly.
#[derive(Debug, Default)]
pub struct PassthroughComposer;

impl ProviderComposer for PassthroughComposer {
    fn validate(
        &self,
        provider_id: &str,
        base: Option<&Provider>,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
    ) -> Result<(), String> {
        // The one structural rule of `validateExtensionProvider` that is not composition: a registration
        // that supplies a stream function must name the api it serves.
        if let Some(extension) = extension
            && extension.get("streamSimple").is_some()
            && extension.get("api").is_none()
        {
            return Err(format!(
                "Provider {provider_id}: \"api\" is required when registering streamSimple."
            ));
        }
        if config.is_some() || extension.is_some() || base.is_none() {
            return Err(COMPOSITION_UNAVAILABLE.to_owned());
        }
        Ok(())
    }

    fn compose(
        &self,
        provider_id: &str,
        base: Option<&Provider>,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
    ) -> Result<Provider, String> {
        if config.is_some() || extension.is_some() {
            return Err(COMPOSITION_UNAVAILABLE.to_owned());
        }
        match base {
            Some(provider) => Ok(rebuild_provider(provider)),
            None => Err(format!(
                "Provider {provider_id} has no built-in definition and no composition is available"
            )),
        }
    }

    fn with_virtual_models(
        &self,
        provider_id: &str,
        provider: Option<&Provider>,
        virtual_models: &[Model],
    ) -> Result<Provider, String> {
        // `withVirtualModels`: the same rule `core::virtual_models::with_virtual_models` applies to a
        // model catalog, expressed here over a `Provider`. A virtual model hides a physical **chat**
        // model with the same id and never another virtual one; a provider with no physical models
        // becomes one that only lists the virtual ones, with a keyless auth; and every stream member of
        // such a provider fails until the model is routed.
        let Some(provider) = provider else {
            let auth = ProviderAuth {
                api_key: Some(Arc::new(EnvApiKeyAuth::new(
                    "Virtual model",
                    Vec::<String>::new(),
                ))),
                ..ProviderAuth::default()
            };
            return Provider::create(CreateProviderOptions {
                id: provider_id.to_owned(),
                name: Some(provider_id.to_owned()),
                models: virtual_models.iter().cloned().map(AnyModel::Chat).collect(),
                auth,
                api: ApiImplementations::Single(Arc::new(unrouted_streams())),
                classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
            });
        };
        let mut models: Vec<AnyModel> = provider
            .all_models()
            .iter()
            .filter(|model| {
                let hidden = model.model_type() == ModelType::Chat
                    && !is_virtual_model(model)
                    && virtual_models
                        .iter()
                        .any(|virtual_model| virtual_model.id == model.id());
                !hidden
            })
            .cloned()
            .collect();
        models.extend(virtual_models.iter().cloned().map(AnyModel::Chat));
        Provider::create(CreateProviderOptions {
            id: provider.id.clone(),
            name: Some(provider.name.clone()),
            models,
            auth: provider.auth.clone(),
            api: provider.api.clone(),
            classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
        })
    }

    fn configured_auth_status(
        &self,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
    ) -> Option<AuthStatus> {
        // `configuredApiKey` is `extension?.apiKey ?? config?.apiKey`; the rest of
        // `configuredRequestAuthStatus` needs no composition, only the config-value rules that are ported.
        let api_key = extension
            .and_then(|value| value.get("apiKey"))
            .or_else(|| config.and_then(|value| value.get("apiKey")))
            .and_then(JsonValue::as_str)?;
        if crate::resolve_config_value::is_command_config_value(api_key) {
            return Some(AuthStatus::configured(AuthSource::ModelsJsonCommand));
        }
        let names = crate::resolve_config_value::get_config_value_env_var_names(api_key);
        if !names.is_empty() {
            return Some(AuthStatus {
                configured: crate::resolve_config_value::is_config_value_configured(api_key, None),
                source: Some(AuthSource::Environment),
                label: Some(names.join(", ")),
            });
        }
        Some(AuthStatus::configured(if extension.is_some() {
            AuthSource::Fallback
        } else {
            AuthSource::ModelsJsonKey
        }))
    }

    fn configured_model_headers(
        &self,
        model: &AnyModel,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
        env: Option<&ProviderEnv>,
    ) -> Result<Option<ProviderHeaders>, String> {
        // `{...config.headers, ...extension.headers}`, resolved value by value. The model's own headers are
        // merged by the caller, which is why they are not read here.
        let mut headers = ProviderHeaders::default();
        let env: Option<crate::resolve_config_value::EnvValues> = env.map(|env| {
            env.iter()
                .map(|(name, value)| (name.to_owned(), value.clone()))
                .collect()
        });
        for source in [config, extension] {
            let Some(declared) = source
                .and_then(|value| value.get("headers"))
                .and_then(JsonValue::as_object)
            else {
                continue;
            };
            for (name, value) in declared.iter() {
                let Some(text) = value.as_str() else {
                    continue;
                };
                let resolved = crate::resolve_config_value::resolve_config_value_or_throw(
                    text,
                    &format!(
                        "model \"{}/{}\" header \"{name}\"",
                        model.provider().as_str(),
                        model.id()
                    ),
                    env.as_ref(),
                )
                .map_err(|error| error.message())?;
                headers.insert(name, Some(resolved));
            }
        }
        Ok((!headers.is_empty()).then_some(headers))
    }
}

/// A provider as a fresh value, so a caller cannot mutate the runtime's copy.
fn rebuild_provider(provider: &Provider) -> Provider {
    Provider::create(CreateProviderOptions {
        id: provider.id.clone(),
        name: Some(provider.name.clone()),
        models: provider.all_models().to_vec(),
        auth: provider.auth.clone(),
        api: provider.api.clone(),
        classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
    })
    .expect("a provider that exists has an api")
}

/// The stream members of a provider that only lists virtual models: every request fails until it is
/// routed, which is the original's `unroutedStream`.
fn unrouted_streams() -> ProviderStreams {
    let member: StreamMember = Arc::new(|model: &Model, _: &TranscriptContext, _| {
        let message = format!(
            "Virtual model {}/{} must be routed before streaming",
            model.provider.as_str(),
            model.id
        );
        let (sender, stream) = dpi_ai_core::stream::AssistantMessageEventStream::new(
            dpi_ai_core::stream::StreamTiming::frozen(),
        );
        sender.end(Some(setup_error_message(
            model.api.clone(),
            model.provider.clone(),
            model.id.clone(),
            StopReason::Error,
            message,
            0.0,
        )));
        stream
    });
    ProviderStreams {
        stream: Arc::clone(&member),
        stream_simple: member,
    }
}

/// `isVirtualModel`: whether a model is a virtual catalog entry.
#[must_use]
pub fn is_virtual_model(model: &AnyModel) -> bool {
    match model {
        AnyModel::Chat(chat) => chat.api.as_str() == VIRTUAL_MODEL_API,
        AnyModel::Image(_) | AnyModel::Classifier(_) => false,
    }
}

/// The runtime's cached view of what exists and what is usable.
#[derive(Clone, Debug, Default)]
struct Snapshot {
    all: Vec<Model>,
    available: Vec<Model>,
    configured_providers: Vec<String>,
    stored_providers: Vec<String>,
    /// `None` is the original's `undefined`: checked, and not configured.
    auth: BTreeMap<String, Option<AuthCheck>>,
}

impl Snapshot {
    fn has_configured(&self, provider_id: &str) -> bool {
        self.configured_providers.iter().any(|id| id == provider_id)
    }

    fn has_stored(&self, provider_id: &str) -> bool {
        self.stored_providers.iter().any(|id| id == provider_id)
    }

    fn mark_configured(&mut self, provider_id: &str) {
        if !self.has_configured(provider_id) {
            self.configured_providers.push(provider_id.to_owned());
        }
    }

    fn unmark_configured(&mut self, provider_id: &str) {
        self.configured_providers.retain(|id| id != provider_id);
    }

    /// `available: all.filter(model => configuredProviders.has(model.provider))`.
    fn recompute_available(&mut self) {
        let configured = self.configured_providers.clone();
        self.available = self
            .all
            .iter()
            .filter(|model| configured.iter().any(|id| id == model.provider.as_str()))
            .cloned()
            .collect();
    }
}

/// `RefreshResult`, as `ModelsRefreshResult`.
#[derive(Clone, Debug, Default)]
pub struct RefreshResult {
    /// Whether the caller cancelled it.
    pub aborted: bool,
    /// Per-provider failures, when a refresh could report them.
    pub errors: BTreeMap<String, String>,
}

/// The runtime: `ModelRuntime`.
///
/// Every mutating method takes `&self`: the runtime is shared by the session, the extension runner and the
/// UI, and the original's fields are mutable JavaScript state. Both tables are behind mutexes so a rebuild
/// cannot interleave with a read.
pub struct ModelRuntime {
    composer: Arc<dyn ProviderComposer>,
    credentials: RuntimeCredentials,
    builtins: Mutex<BTreeMap<String, Arc<Provider>>>,
    default_builtins: BTreeMap<String, Arc<Provider>>,
    native_extension_providers: Mutex<BTreeMap<String, Arc<Provider>>>,
    extension_providers: Mutex<BTreeMap<String, JsonValue>>,
    virtual_models: Mutex<BTreeMap<String, BTreeMap<String, VirtualModelRegistration>>>,
    composition_errors: Mutex<BTreeMap<String, String>>,
    providers: Mutex<BTreeMap<String, Arc<Provider>>>,
    snapshot: Mutex<Snapshot>,
    availability_refresh_seq: Mutex<u64>,
    availability_error_seq: Mutex<u64>,
    provider_availability_seq: Mutex<BTreeMap<String, u64>>,
    availability_error: Mutex<Option<String>>,
    credential_locks: tokio::sync::Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    config: Mutex<Arc<JsonValue>>,
    models_path: Option<String>,
    catalog_store: Arc<dyn CatalogStore>,
    model_network_enabled: bool,
}

impl std::fmt::Debug for ModelRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModelRuntime")
            .field("provider_ids", &self.provider_ids())
            .field("error", &self.get_error())
            .finish_non_exhaustive()
    }
}

impl ModelRuntime {
    /// `ModelRuntime.create`'s defaults, applied to a caller-supplied built-in catalog.
    ///
    /// `providers` is the original's `builtinProviders()`: this crate has no generated `providers/all`
    /// table, and the 98 built-ins are data a host supplies. What this owns is every default around them:
    /// which `models.json` path, which catalog store, whether the create-time refresh reaches the network.
    #[must_use]
    pub fn build(
        mut options: ModelRuntimeOptions,
        agent_dir: &str,
        providers: Vec<Arc<Provider>>,
        composer: Arc<dyn ProviderComposer>,
    ) -> Self {
        let models_path = options.resolved_models_path(agent_dir);
        let config = load_models_config(models_path.as_deref());
        let offline = std::env::var("DPI_OFFLINE").is_ok();
        // The original's default store is `FileModelsStore(modelsStorePath)` next to `models.json`;
        // [`FileCatalogStore`] is that store behind this module's synchronous seam. `models_path:
        // Some(None)` - no `models.json` at all - is also when the original picks the in-memory store.
        let default_store_path = models_path.as_ref().and_then(|_| {
            options
                .models_store_path
                .clone()
                .or_else(|| options.default_models_store_path(agent_dir))
        });
        let catalog_store: Arc<dyn CatalogStore> = match options.models_store.take() {
            Some(store) => store,
            None => match default_store_path {
                Some(path) => Arc::new(FileCatalogStore::new(&path)),
                None => Arc::new(InMemoryCatalogStore::new()),
            },
        };
        Self {
            composer,
            credentials: RuntimeCredentials::new(
                options
                    .credentials
                    .unwrap_or_else(|| Arc::new(dpi_ai::auth::InMemoryCredentialStore::new())),
            ),
            builtins: Mutex::new(BTreeMap::new()),
            default_builtins: providers
                .into_iter()
                .map(|provider| (provider.id.clone(), provider))
                .collect(),
            native_extension_providers: Mutex::new(BTreeMap::new()),
            extension_providers: Mutex::new(BTreeMap::new()),
            virtual_models: Mutex::new(BTreeMap::new()),
            composition_errors: Mutex::new(BTreeMap::new()),
            providers: Mutex::new(BTreeMap::new()),
            snapshot: Mutex::new(Snapshot::default()),
            availability_refresh_seq: Mutex::new(0),
            availability_error_seq: Mutex::new(0),
            provider_availability_seq: Mutex::new(BTreeMap::new()),
            availability_error: Mutex::new(None),
            credential_locks: tokio::sync::Mutex::new(BTreeMap::new()),
            config: Mutex::new(Arc::new(JsonValue::Object(config))),
            models_path,
            catalog_store,
            model_network_enabled: !offline,
        }
    }

    /// The loaded `models.json`, as the runtime sees it.
    #[must_use]
    pub fn config(&self) -> Arc<JsonValue> {
        Arc::clone(&self.config.lock().expect("model runtime config lock"))
    }

    /// The `models.json` path, when there is one.
    #[must_use]
    pub fn models_path(&self) -> Option<&str> {
        self.models_path.as_deref()
    }

    /// The credential overlay, for the runtime-key paths.
    #[must_use]
    pub fn credentials(&self) -> &RuntimeCredentials {
        &self.credentials
    }

    /// The catalog store the remote-catalog refresh would use.
    #[must_use]
    pub fn catalog_store(&self) -> &Arc<dyn CatalogStore> {
        &self.catalog_store
    }

    /// Whether the process is not offline, which is the first half of `refreshFromNetwork`.
    #[must_use]
    pub fn model_network_enabled(&self) -> bool {
        self.model_network_enabled
    }

    // ---------------------------------------------------------------------
    // Provider table
    // ---------------------------------------------------------------------

    /// `providerIds`: the union of the five sources, in the original's order.
    #[must_use]
    pub fn provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        let mut push = |id: &String| {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        };
        for id in self.builtins.lock().expect("builtins lock").keys() {
            push(id);
        }
        for id in self
            .native_extension_providers
            .lock()
            .expect("native providers lock")
            .keys()
        {
            push(id);
        }
        let config_ids: Vec<String> = self
            .config()
            .get("providers")
            .and_then(JsonValue::as_object)
            .map(|providers| providers.keys().map(str::to_owned).collect())
            .unwrap_or_default();
        for id in &config_ids {
            push(id);
        }
        for id in self
            .extension_providers
            .lock()
            .expect("extension providers lock")
            .keys()
        {
            push(id);
        }
        for id in self
            .virtual_models
            .lock()
            .expect("virtual models lock")
            .keys()
        {
            push(id);
        }
        ids
    }

    /// `config.getProvider(id)`.
    #[must_use]
    pub fn config_provider(&self, provider_id: &str) -> Option<JsonValue> {
        self.config()
            .get("providers")
            .and_then(|providers| providers.get(provider_id))
            .cloned()
    }

    /// `composeProvider`: the provider without virtual models.
    fn compose_provider(&self, provider_id: &str) -> Option<Arc<Provider>> {
        let base = self
            .native_extension_providers
            .lock()
            .expect("native providers lock")
            .get(provider_id)
            .or({
                // A second lookup so the two guards cannot deadlock on one lock.
                None
            })
            .cloned()
            .or_else(|| {
                self.builtins
                    .lock()
                    .expect("builtins lock")
                    .get(provider_id)
                    .cloned()
            });
        let config = self.config_provider(provider_id);
        let extension = self
            .extension_providers
            .lock()
            .expect("extension providers lock")
            .get(provider_id)
            .cloned();
        if config.is_none() && extension.is_none() {
            // No overlays: the built-in is used untouched, which is the only way its auth, login and
            // stream behaviour stay exactly right.
            self.set_composition_error(provider_id, None);
            return base;
        }
        match self.composer.compose(
            provider_id,
            base.as_deref(),
            config.as_ref(),
            extension.as_ref(),
        ) {
            Ok(provider) => {
                self.set_composition_error(provider_id, None);
                Some(Arc::new(provider))
            }
            Err(message) => {
                self.set_composition_error(provider_id, Some(&message));
                base
            }
        }
    }

    /// `recomposeProvider`: install the composed provider, with its virtual models, in the listing.
    fn recompose_provider(&self, provider_id: &str) -> Option<Arc<Provider>> {
        let provider = self.compose_provider(provider_id);
        let catalog_entries: Vec<Model> = self
            .virtual_models
            .lock()
            .expect("virtual models lock")
            .get(provider_id)
            .map(|models| {
                models
                    .values()
                    .map(|entry| entry.catalog_entry.clone())
                    .collect()
            })
            .unwrap_or_default();
        if catalog_entries.is_empty() {
            match &provider {
                Some(provider) => self.install_provider(provider),
                None => self.remove_provider(provider_id),
            }
            return provider;
        }
        match self
            .composer
            .with_virtual_models(provider_id, provider.as_deref(), &catalog_entries)
        {
            Ok(composed) => self.install_provider(&Arc::new(composed)),
            Err(message) => self.set_composition_error(provider_id, Some(&message)),
        }
        provider
    }

    /// `rebuildProviders`: clear, recompose every id, re-derive the snapshot.
    ///
    /// Clearing first is what makes the listing match the union exactly: a provider that lost its last
    /// definition would otherwise linger.
    pub fn rebuild_providers(&self) {
        self.configure_radius_providers();
        self.providers.lock().expect("provider table lock").clear();
        self.composition_errors
            .lock()
            .expect("composition error lock")
            .clear();
        for provider_id in self.provider_ids() {
            self.recompose_provider(&provider_id);
        }
        self.update_model_snapshot();
    }

    /// `configureRadiusProviders`: restore the built-ins, then replace a `models.json` radius provider's
    /// definition with the radius factory's.
    ///
    /// The restore matters on its own: a provider added to `builtins` by a radius configuration must not
    /// survive a rebuild that no longer configures it, or the table would grow with the file's history.
    /// The restore is also where each built-in is decorated with the catalog the store holds
    /// ([`Self::decorate_builtin`]), which is the original's map over `builtinProviders()`.
    ///
    /// The replacement needs `builtinProviderCatalog.radiusProvider`, which is `dpi-ai`'s generated
    /// catalog and is not ported, so a provider that asks for the radius flow is recorded as a composition
    /// failure naming that piece. Refusing keeps the failure at rebuild time: a radius provider left as its
    /// built-in definition would authenticate against the wrong gateway and fail on the first request.
    fn configure_radius_providers(&self) {
        // Decorating outside the lock: a decoration reads the catalog store, which is a file lock.
        let restored: Vec<(String, Arc<Provider>)> = self
            .default_builtins
            .iter()
            .map(|(provider_id, provider)| (provider_id.clone(), self.decorate_builtin(provider)))
            .collect();
        {
            let mut builtins = self.builtins.lock().expect("builtins lock");
            builtins.clear();
            for (provider_id, provider) in restored {
                builtins.insert(provider_id, provider);
            }
        }
        let config = self.config();
        let Some(providers) = config.get("providers").and_then(JsonValue::as_object) else {
            return;
        };
        for (provider_id, provider) in providers.iter() {
            let is_radius = provider.get("oauth").and_then(JsonValue::as_str) == Some("radius");
            let Some(base_url) = provider.get("baseUrl").and_then(JsonValue::as_str) else {
                continue;
            };
            if !is_radius {
                continue;
            }
            // `radiusProvider({ id: providerId, name: config.name ?? providerId, gateway })`:
            // `config.baseUrl.replace(/\/v1\/?$/u, "")`. The provider is a rename of the built-in
            // factory's, because the factory composes `piMessagesApi()` streams and
            // `piDecisionApi()` classifiers - the same implementation objects the built-in already
            // holds, since neither is parameterized by the gateway.
            let gateway =
                dpi_ai::radius_config::normalize_radius_gateway_url(&strip_trailing_v1(base_url));
            let Some(factory) = self.builtins_id("radius") else {
                self.set_composition_error(
                    provider_id,
                    Some("a models.json radius provider needs the built-in `radius` provider, which this catalog does not carry"),
                );
                continue;
            };
            let name = provider
                .get("name")
                .and_then(JsonValue::as_str)
                .unwrap_or(provider_id);
            // A custom gateway owns its catalog: the shipped baseline is for the default gateway
            // only, so a renamed provider starts empty and fills from `refreshModels`.
            let models = if gateway == dpi_ai::radius_config::DEFAULT_RADIUS_GATEWAY {
                factory
                    .all_models()
                    .iter()
                    .map(|model| model.rebound(provider_id))
                    .collect()
            } else {
                Vec::new()
            };
            let composed = factory.with_identity(provider_id, name).with_models(models);
            let mut builtins = self.builtins.lock().expect("builtins lock");
            builtins.insert(provider_id.to_string(), Arc::new(composed));
        }
    }

    /// `ModelRuntime.create`'s decoration: a built-in plus the catalog the store holds for it.
    ///
    /// The original maps `builtinProviderCatalog.builtinProviders()` through
    /// `withRemoteCatalog(provider, catalogBaseUrl, builtinModelDataGeneratedAt)` before the runtime
    /// exists, with two exceptions stated in place: `radius` is returned unchanged, and `openrouter`
    /// takes `withPersonalizedCatalog` because its catalog is narrowed to the models, limits and
    /// prices of the user's key. Repeating the map on every rebuild rather than once at construction
    /// is what makes the restore part of a refresh: the store may have been written since, and a
    /// rebuild is when the original's `refreshModels` restore runs again.
    ///
    /// Only a provider whose id is in `dpi-ai`'s generated catalog is decorated. A provider
    /// `models.json` declares is not a built-in, and the original never wraps it: its catalog is the
    /// file's.
    fn decorate_builtin(&self, provider: &Arc<Provider>) -> Arc<Provider> {
        if dpi_ai::providers_all::provider_spec(&provider.id).is_none() {
            return Arc::clone(provider);
        }
        match provider.id.as_str() {
            // `if (provider.id === "radius") return provider;`
            "radius" => Arc::clone(provider),
            // `withPersonalizedCatalog(provider, personalizeOpenRouterCatalog, ...)`, of which the
            // restore half is all a store entry can express; the personalizer is not ported.
            "openrouter" => {
                with_personalized_catalog(provider, self.catalog_store.read("openrouter").as_ref())
            }
            _ => with_remote_catalog(
                provider,
                self.catalog_store.read(&provider.id).as_ref(),
                dpi_ai::providers_all::get_builtin_model_data_generated_at(),
            ),
        }
    }

    /// `updateModelSnapshot`: refresh the model list, keeping the auth-derived halves.
    fn update_model_snapshot(&self) {
        let all = self.get_models(None);
        let mut snapshot = self.snapshot.lock().expect("snapshot lock");
        snapshot.all = all;
        snapshot.recompute_available();
    }

    fn install_provider(&self, provider: &Arc<Provider>) {
        self.providers
            .lock()
            .expect("provider table lock")
            .insert(provider.id.clone(), Arc::clone(provider));
    }

    fn remove_provider(&self, provider_id: &str) {
        self.providers
            .lock()
            .expect("provider table lock")
            .remove(provider_id);
    }

    fn set_composition_error(&self, provider_id: &str, message: Option<&str>) {
        let mut errors = self
            .composition_errors
            .lock()
            .expect("composition error lock");
        match message {
            Some(message) => {
                errors.insert(provider_id.to_owned(), message.to_owned());
            }
            None => {
                errors.remove(provider_id);
            }
        }
    }

    /// `getProviders`, in id order.
    #[must_use]
    pub fn get_providers(&self) -> Vec<Arc<Provider>> {
        self.providers
            .lock()
            .expect("provider table lock")
            .values()
            .cloned()
            .collect()
    }

    /// `getProvider`.
    #[must_use]
    pub fn get_provider(&self, provider_id: &str) -> Option<Arc<Provider>> {
        self.providers
            .lock()
            .expect("provider table lock")
            .get(provider_id)
            .cloned()
    }

    // ---------------------------------------------------------------------
    // Model reads
    // ---------------------------------------------------------------------

    /// `getModels(providerId)`: chat models only.
    #[must_use]
    pub fn get_models(&self, provider_id: Option<&str>) -> Vec<Model> {
        let providers = match provider_id {
            Some(id) => self.get_provider(id).into_iter().collect::<Vec<_>>(),
            None => self.get_providers(),
        };
        providers
            .iter()
            .flat_map(|provider| {
                provider
                    .models()
                    .iter()
                    .filter_map(chat_model)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// `getModel(providerId, modelId)`.
    #[must_use]
    pub fn get_model(&self, provider_id: &str, model_id: &str) -> Option<Model> {
        self.get_models(Some(provider_id))
            .into_iter()
            .find(|model| model.id == model_id)
    }

    /// `getModelsOfType(type, providerId)`.
    #[must_use]
    pub fn get_models_of_type(
        &self,
        model_type: ModelType,
        provider_id: Option<&str>,
    ) -> Vec<AnyModel> {
        let providers = match provider_id {
            Some(id) => self.get_provider(id).into_iter().collect::<Vec<_>>(),
            None => self.get_providers(),
        };
        providers
            .iter()
            .flat_map(|provider| {
                provider
                    .all_models()
                    .iter()
                    .filter(|model| model.model_type() == model_type)
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// `getModelOfType(type, providerId, modelId)`.
    #[must_use]
    pub fn get_model_of_type(
        &self,
        model_type: ModelType,
        provider_id: &str,
        model_id: &str,
    ) -> Option<AnyModel> {
        self.get_models_of_type(model_type, Some(provider_id))
            .into_iter()
            .find(|model| model.id() == model_id)
    }

    /// `getAllModels(providerId)`: every type.
    #[must_use]
    pub fn get_all_models(&self, provider_id: Option<&str>) -> Vec<AnyModel> {
        let providers = match provider_id {
            Some(id) => self.get_provider(id).into_iter().collect::<Vec<_>>(),
            None => self.get_providers(),
        };
        providers
            .iter()
            .flat_map(|provider| provider.all_models().to_vec())
            .collect()
    }

    /// `getAvailableSnapshot`: the last availability pass's usable models.
    #[must_use]
    pub fn get_available_snapshot(&self) -> Vec<Model> {
        self.snapshot
            .lock()
            .expect("snapshot lock")
            .available
            .clone()
    }

    /// `getError`: the configuration errors a user is shown, or `None`.
    ///
    /// One `models.json` failure, then one line per uncomposable provider, then the availability failure,
    /// joined by a blank line. The order is the order the CLI prints.
    #[must_use]
    pub fn get_error(&self) -> Option<String> {
        let mut errors: Vec<String> = Vec::new();
        if let Some(message) = self.config().get("__error").and_then(JsonValue::as_str) {
            errors.push(message.to_owned());
        }
        for (provider_id, message) in self
            .composition_errors
            .lock()
            .expect("composition error lock")
            .iter()
        {
            errors.push(format!("Provider \"{provider_id}\": {message}"));
        }
        if let Some(message) = self
            .availability_error
            .lock()
            .expect("availability error lock")
            .as_ref()
        {
            errors.push(format!("Availability refresh: {message}"));
        }
        (!errors.is_empty()).then(|| errors.join("\n\n"))
    }

    // ---------------------------------------------------------------------
    // Auth
    // ---------------------------------------------------------------------

    /// `checkAuth(providerId)`.
    ///
    /// A stored OAuth token counts only for a provider with an OAuth flow; a provider with no api-key auth
    /// is unconfigured; an api-key `check` is used when the provider declares one, and otherwise the full
    /// resolution decides.
    pub async fn check_auth(&self, provider_id: &str) -> Option<AuthCheck> {
        let provider = self.get_provider(provider_id)?;
        let credential = read_credential(&self.credentials, provider_id).await.ok()?;
        self.check_provider_auth(&provider, credential.as_ref())
            .await
            .ok()?
    }

    /// `checkProviderAuth`: whether one provider is configured, given its stored credential.
    async fn check_provider_auth(
        &self,
        provider: &Provider,
        credential: Option<&dpi_ai::auth::Credential>,
    ) -> Result<Option<AuthCheck>, ModelsError> {
        if credential.is_some_and(|credential| credential.type_name() == "oauth") {
            return Ok(provider.auth.oauth.as_ref().map(|_| AuthCheck {
                source: Some("OAuth".to_owned()),
                kind: AuthCheckType::OAuth,
            }));
        }
        let Some(api_key_auth) = &provider.auth.api_key else {
            return Ok(None);
        };
        let signal = Signal::new(None);
        let api_key_credential = credential.and_then(|credential| match credential {
            dpi_ai::auth::Credential::ApiKey { key, env, .. } => Some(ApiKeyCredential {
                key: key.clone(),
                env: env.clone(),
                extra: Default::default(),
            }),
            dpi_ai::auth::Credential::OAuth { .. } => None,
        });
        if let Some(check) = api_key_auth
            .check(
                &dpi_ai::auth::ProcessAuthContext,
                api_key_credential.as_ref(),
                &signal,
            )
            .await?
        {
            return Ok(Some(check));
        }
        let resolution = resolve_provider_auth(
            provider.id.as_str(),
            &provider.auth,
            &self.credentials,
            &dpi_ai::auth::ProcessAuthContext,
            None,
        )
        .await?;
        Ok(resolution.map(|resolution| AuthCheck {
            source: resolution.source,
            kind: AuthCheckType::ApiKey,
        }))
    }

    /// `getAvailable(providerId)`: the usable models, or the cached snapshot for all providers.
    ///
    /// A per-provider call runs the check; the all-providers form runs a full availability pass and
    /// answers the snapshot, which is what keeps two calls in one turn consistent.
    pub async fn get_available(&self, provider_id: Option<&str>) -> Vec<Model> {
        match provider_id {
            Some(id) => self.available_for_provider(id).await,
            None => {
                let _ = self.queue_availability_refresh().await;
                self.get_available_snapshot()
            }
        }
    }

    /// One provider's usable models, `getAvailable(id)`.
    async fn available_for_provider(&self, provider_id: &str) -> Vec<Model> {
        let Some(provider) = self.get_provider(provider_id) else {
            return Vec::new();
        };
        let Ok(credential) = read_credential(&self.credentials, provider_id).await else {
            return Vec::new();
        };
        match self
            .check_provider_auth(&provider, credential.as_ref())
            .await
        {
            Ok(Some(_)) => provider
                .models()
                .iter()
                .filter_map(chat_model)
                .collect::<Vec<_>>(),
            Ok(None) | Err(_) => Vec::new(),
        }
    }

    /// Whether one provider is configured, as the availability pass decides it.
    async fn provider_is_configured(&self, provider_id: &str) -> bool {
        let Some(provider) = self.get_provider(provider_id) else {
            return false;
        };
        let Ok(credential) = read_credential(&self.credentials, provider_id).await else {
            return false;
        };
        matches!(
            self.check_provider_auth(&provider, credential.as_ref())
                .await,
            Ok(Some(_))
        )
    }

    /// `getAllAvailable(providerId)`, narrowed to one type: `getAvailableOfType`.
    ///
    /// The original's `getAvailableOfType` is `getAllAvailable` filtered by type, and `getAllAvailable`
    /// is every authenticated provider's *whole* catalog - chat, image and classifier - with a
    /// provider's own chat filter applied to its chat models. The snapshot keeps chat models only, so
    /// the other types are answered from the providers' catalogs for the providers the same pass
    /// marked configured. A per-provider call checks that provider rather than refreshing the pass,
    /// exactly as [`Self::get_available`] does.
    pub async fn get_available_of_type(
        &self,
        model_type: ModelType,
        provider_id: Option<&str>,
    ) -> Vec<AnyModel> {
        let configured: Vec<String> = match provider_id {
            Some(id) => {
                if !self.provider_is_configured(id).await {
                    return Vec::new();
                }
                vec![id.to_owned()]
            }
            None => {
                let _ = self.queue_availability_refresh().await;
                self.snapshot
                    .lock()
                    .expect("snapshot lock")
                    .configured_providers
                    .clone()
            }
        };
        self.get_all_models(provider_id)
            .into_iter()
            .filter(|model| {
                model.model_type() == model_type
                    && configured.iter().any(|id| id == model.provider().as_str())
            })
            .collect()
    }

    /// `queueAvailabilityRefresh`: one full pass, answering the new snapshot.
    ///
    /// The sequence numbers are the original's race guard: a pass that finishes after a newer one started
    /// is discarded, and an error is only recorded by the newest pass. Without them a slow check for a
    /// provider the user just logged out of would re-mark it configured.
    async fn queue_availability_refresh(&self) -> Result<(), ModelsError> {
        let seq = bump(
            &self.availability_refresh_seq,
            "availability refresh counter",
        );
        for value in self
            .provider_availability_seq
            .lock()
            .expect("provider availability counter")
            .values_mut()
        {
            *value += 1;
        }
        let error_seq = bump(&self.availability_error_seq, "availability error counter");
        match self.run_availability_refresh(seq, error_seq).await {
            Ok(()) => Ok(()),
            Err(error) => {
                if *self
                    .availability_error_seq
                    .lock()
                    .expect("availability error counter")
                    == error_seq
                {
                    *self
                        .availability_error
                        .lock()
                        .expect("availability error lock") = Some(error.message.clone());
                }
                Err(error)
            }
        }
    }

    /// `runAvailabilityRefresh`: check every provider, then replace the snapshot.
    async fn run_availability_refresh(&self, seq: u64, error_seq: u64) -> Result<(), ModelsError> {
        let mut checks: Vec<(String, Option<AuthCheck>)> = Vec::new();
        for provider in self.get_providers() {
            let credential = read_credential(&self.credentials, &provider.id).await?;
            let check = self
                .check_provider_auth(&provider, credential.as_ref())
                .await?;
            checks.push((provider.id.clone(), check));
        }
        let credentials = self.credentials.list().await?;
        if *self
            .availability_refresh_seq
            .lock()
            .expect("availability refresh counter")
            != seq
        {
            // A newer pass started while this one ran: its answer wins.
            return Ok(());
        }
        let configured = checks
            .iter()
            .filter(|(_, check)| check.is_some())
            .map(|(provider_id, _)| provider_id.clone())
            .collect();
        let stored = credentials
            .iter()
            .map(|entry| entry.provider_id.clone())
            .collect();
        {
            let mut snapshot = self.snapshot.lock().expect("snapshot lock");
            *snapshot = Snapshot {
                all: snapshot.all.clone(),
                available: Vec::new(),
                configured_providers: configured,
                stored_providers: stored,
                auth: checks.into_iter().collect(),
            };
            snapshot.recompute_available();
        }
        if *self
            .availability_error_seq
            .lock()
            .expect("availability error counter")
            == error_seq
        {
            *self
                .availability_error
                .lock()
                .expect("availability error lock") = None;
        }
        Ok(())
    }

    /// `getRegisteredProviderConfig`: the extension registration stored for a provider.
    #[must_use]
    pub fn get_registered_provider_config(&self, provider_id: &str) -> Option<JsonValue> {
        self.extension_providers
            .lock()
            .expect("extension providers lock")
            .get(provider_id)
            .cloned()
    }

    /// `getRegisteredProviderIds`: extension registrations, native ones included, first-seen order.
    #[must_use]
    pub fn get_registered_provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for id in self
            .extension_providers
            .lock()
            .expect("extension providers lock")
            .keys()
            .chain(
                self.native_extension_providers
                    .lock()
                    .expect("native providers lock")
                    .keys(),
            )
        {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// `getRegisteredNativeProvider`.
    #[must_use]
    pub fn get_registered_native_provider(&self, provider_id: &str) -> Option<Arc<Provider>> {
        self.native_extension_providers
            .lock()
            .expect("native providers lock")
            .get(provider_id)
            .cloned()
    }

    /// The built-in catalog's provider for an id, before any decoration.
    ///
    /// `radiusProvider` is a factory over the built-in `radius` provider's own implementations, so
    /// composing a configured radius provider starts from the catalog entry rather than rebuilding
    /// the streams and classifiers.
    fn builtins_id(&self, provider_id: &str) -> Option<Arc<Provider>> {
        self.default_builtins.get(provider_id).cloned()
    }

    /// `isUsingOAuth`: the last availability pass found an OAuth credential.
    #[must_use]
    pub fn is_using_oauth(&self, provider_id: &str) -> bool {
        self.snapshot
            .lock()
            .expect("snapshot lock")
            .auth
            .get(provider_id)
            .and_then(|check| check.as_ref())
            .is_some_and(|check| check.kind == AuthCheckType::OAuth)
    }

    /// `isUsingSubscription`: OAuth, and the provider says it is a subscription.
    #[must_use]
    pub fn is_using_subscription(&self, provider_id: &str) -> bool {
        self.is_using_oauth(provider_id)
            && self
                .get_provider(provider_id)
                .and_then(|provider| {
                    provider
                        .auth
                        .oauth
                        .as_ref()
                        .map(|oauth| oauth.is_subscription())
                })
                .unwrap_or(false)
    }

    /// `hasConfiguredAuth`: the last availability pass marked the provider configured.
    #[must_use]
    pub fn has_configured_auth(&self, provider_id: &str) -> bool {
        self.snapshot
            .lock()
            .expect("snapshot lock")
            .has_configured(provider_id)
    }

    /// `getAuth(providerId | model)`: the request auth, with a model's configured headers merged on top.
    pub async fn get_auth(
        &self,
        target: AuthTarget<'_>,
        overrides: AuthResolutionOverrides,
    ) -> Result<Option<AuthResult>, ModelsError> {
        let provider_id = target.provider_id().to_owned();
        let model = match &target {
            AuthTarget::Model(model) => Some((*model).clone()),
            AuthTarget::Provider(_) => None,
        };
        let provider = self.get_provider(&provider_id);
        let resolution = get_auth(
            target,
            provider.as_ref().map(|provider| &provider.auth),
            &self.credentials,
            &dpi_ai::auth::ProcessAuthContext,
            Some(&overrides),
        )
        .await?;
        let Some(resolution) = resolution else {
            return Ok(None);
        };
        // A provider-id target has no model headers, so the resolution is already final.
        let Some(model) = model else {
            return Ok(Some(resolution));
        };
        let mut env = resolution.env.clone().unwrap_or_default();
        for (name, value) in overrides.env.clone().unwrap_or_default().iter() {
            env.insert(name, value.clone());
        }
        let configured = self
            .composer
            .configured_model_headers(
                &model,
                self.config_provider(&provider_id).as_ref(),
                self.extension_providers
                    .lock()
                    .expect("extension providers lock")
                    .get(&provider_id),
                (!env.is_empty()).then_some(&env),
            )
            .map_err(|message| ModelsError::new(dpi_ai::auth::ModelsErrorCode::Auth, message))?;
        let mut auth = resolution.auth.clone();
        auth.headers = merge_headers(auth.headers.as_ref(), configured.as_ref());
        Ok(Some(AuthResult { auth, ..resolution }))
    }

    /// `getProviderAuthStatus`: whether `provider_id` is configured, and where from.
    ///
    /// The precedence: a runtime key, then a stored credential (which owns the provider, so it is
    /// configured only when it resolves), then a configured `models.json` or extension key, then an
    /// environment check.
    #[must_use]
    pub fn get_provider_auth_status(&self, provider_id: &str) -> AuthStatus {
        if self.credentials.has_runtime_api_key(provider_id) {
            return AuthStatus::configured(AuthSource::Runtime);
        }
        let (stored, configured, check) = {
            let snapshot = self.snapshot.lock().expect("snapshot lock");
            (
                snapshot.has_stored(provider_id),
                snapshot.has_configured(provider_id),
                snapshot.auth.get(provider_id).cloned().flatten(),
            )
        };
        if stored {
            return AuthStatus {
                configured,
                source: Some(AuthSource::Stored),
                label: None,
            };
        }
        let extension = self
            .extension_providers
            .lock()
            .expect("extension providers lock")
            .get(provider_id)
            .cloned();
        if let Some(status) = self.composer.configured_auth_status(
            self.config_provider(provider_id).as_ref(),
            extension.as_ref(),
        ) {
            return status;
        }
        match check {
            Some(check) => AuthStatus {
                configured: true,
                source: Some(AuthSource::Environment),
                label: check.source,
            },
            None => AuthStatus::unconfigured(),
        }
    }

    // ---------------------------------------------------------------------
    // Credentials
    // ---------------------------------------------------------------------

    /// `setRuntimeApiKey`: store the key for this process and synchronize the view.
    pub async fn set_runtime_api_key(
        &self,
        provider_id: &str,
        api_key: &str,
    ) -> Result<(), CredentialSynchronizationError> {
        let lock = self.provider_lock(provider_id).await;
        let _guard = lock.lock().await;
        self.credentials.set_runtime_api_key(provider_id, api_key);
        self.synchronize_credential_state(provider_id, CredentialOperation::SetRuntimeApiKey)
            .await
    }

    /// `removeRuntimeApiKey`.
    pub async fn remove_runtime_api_key(
        &self,
        provider_id: &str,
    ) -> Result<(), CredentialSynchronizationError> {
        let lock = self.provider_lock(provider_id).await;
        let _guard = lock.lock().await;
        self.credentials.remove_runtime_api_key(provider_id);
        self.synchronize_credential_state(provider_id, CredentialOperation::RemoveRuntimeApiKey)
            .await
    }

    /// `login`'s second half: commit a credential and synchronize the view.
    pub async fn commit_credential(
        &self,
        provider_id: &str,
        operation: CredentialOperation,
        credential: Option<&dpi_ai::auth::Credential>,
    ) -> Result<(), CredentialSynchronizationError> {
        let lock = self.provider_lock(provider_id).await;
        let _guard = lock.lock().await;
        match (operation, credential) {
            (CredentialOperation::Login, Some(credential)) => {
                if let Err(error) = self
                    .credentials
                    .store_credential(provider_id, credential)
                    .await
                {
                    return Err(CredentialSynchronizationError {
                        provider_id: provider_id.to_owned(),
                        operation,
                        cause: error.message,
                    });
                }
            }
            (CredentialOperation::Logout, _) => {
                let _ = self.credentials.delete(provider_id).await;
            }
            (CredentialOperation::Login, None) => {
                return Err(CredentialSynchronizationError {
                    provider_id: provider_id.to_owned(),
                    operation,
                    cause: "no credential to store".to_owned(),
                });
            }
            (CredentialOperation::SetRuntimeApiKey, credential) => {
                if let Some(key) = credential.and_then(dpi_ai::auth::Credential::key) {
                    self.credentials.set_runtime_api_key(provider_id, key);
                }
            }
            (CredentialOperation::RemoveRuntimeApiKey, _) => {
                self.credentials.remove_runtime_api_key(provider_id);
            }
        }
        self.synchronize_credential_state(provider_id, operation)
            .await
    }

    /// `settleCredentialWrites`: wait for every credential write already started.
    ///
    /// The shutdown path uses it because an OAuth refresh may have spent the single-use token; exiting
    /// before the new one is stored would lose the login.
    pub async fn settle_credential_writes(&self) -> usize {
        self.credentials.settled().await
    }

    /// `listCredentials`.
    pub async fn list_credentials(&self) -> Result<Vec<dpi_ai::auth::CredentialInfo>, ModelsError> {
        self.credentials.list().await
    }

    /// `synchronizeCredentialState`: recompose the provider and re-check its availability.
    ///
    /// A failure is a [`CredentialSynchronizationError`] because the credential *was* committed: what
    /// failed is the local view.
    async fn synchronize_credential_state(
        &self,
        provider_id: &str,
        operation: CredentialOperation,
    ) -> Result<(), CredentialSynchronizationError> {
        let fail = |cause: String| CredentialSynchronizationError {
            provider_id: provider_id.to_owned(),
            operation,
            cause,
        };
        self.recompose_provider(provider_id);
        if let Some(message) = self
            .composition_errors
            .lock()
            .expect("composition error lock")
            .get(provider_id)
            .cloned()
        {
            return Err(fail(message));
        }
        self.update_model_snapshot();
        self.refresh_provider_availability(provider_id)
            .await
            .map_err(fail)
    }

    /// `refreshProviderAvailability`: one provider's availability, without a full pass.
    ///
    /// The full pass's sequence is invalidated first, so a pass that started before this credential change
    /// cannot overwrite the result.
    async fn refresh_provider_availability(&self, provider_id: &str) -> Result<(), String> {
        bump(
            &self.availability_refresh_seq,
            "availability refresh counter",
        );
        let provider_seq = {
            let mut per_provider = self
                .provider_availability_seq
                .lock()
                .expect("provider availability counter");
            let entry = per_provider.entry(provider_id.to_owned()).or_insert(0);
            *entry += 1;
            *entry
        };
        let error_seq = bump(&self.availability_error_seq, "availability error counter");
        let Some(provider) = self.get_provider(provider_id) else {
            return Ok(());
        };
        let credential = read_credential(&self.credentials, provider_id)
            .await
            .map_err(|error| error.message)?;
        let check = self
            .check_provider_auth(&provider, credential.as_ref())
            .await
            .map_err(|error| error.message)?;
        let available = self.available_for_provider(provider_id).await;
        if *self
            .provider_availability_seq
            .lock()
            .expect("provider availability counter")
            .get(provider_id)
            .unwrap_or(&0)
            != provider_seq
        {
            // A newer check for the same provider started: its answer wins.
            return Ok(());
        }
        let available_ids: Vec<(String, String)> = available
            .iter()
            .map(|model| (model.provider.as_str().to_owned(), model.id.clone()))
            .collect();
        {
            let mut snapshot = self.snapshot.lock().expect("snapshot lock");
            match &check {
                Some(check) => {
                    snapshot.mark_configured(provider_id);
                    snapshot
                        .auth
                        .insert(provider_id.to_owned(), Some(check.clone()));
                }
                None => {
                    snapshot.unmark_configured(provider_id);
                    snapshot.auth.insert(provider_id.to_owned(), None);
                }
            }
            if credential.is_some() {
                if !snapshot.has_stored(provider_id) {
                    snapshot.stored_providers.push(provider_id.to_owned());
                }
            } else {
                snapshot.stored_providers.retain(|id| id != provider_id);
            }
            // The available list is rebuilt from `all`, so a model that went away with the provider goes
            // too, and one that came back appears in its catalog position.
            snapshot.available = snapshot
                .all
                .iter()
                .filter(|model| {
                    available_ids.iter().any(|(provider, id)| {
                        provider == model.provider.as_str() && *id == model.id
                    })
                })
                .cloned()
                .collect();
        }
        if *self
            .availability_error_seq
            .lock()
            .expect("availability error counter")
            == error_seq
        {
            *self
                .availability_error
                .lock()
                .expect("availability error lock") = None;
        }
        Ok(())
    }

    /// The per-provider serialization lock, `enqueueCredentialOperation`'s chain.
    async fn provider_lock(&self, provider_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.credential_locks.lock().await;
        Arc::clone(
            locks
                .entry(provider_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    // ---------------------------------------------------------------------
    // Refresh, registration
    // ---------------------------------------------------------------------

    /// `refresh`: reload `models.json`, recompose, re-derive availability.
    ///
    /// `providers` narrows the refresh to the listed ones, which is what a credential change uses; the
    /// full form rebuilds everything and runs one availability pass.
    pub async fn refresh(
        &self,
        providers: Option<&[String]>,
        _allow_network: Option<bool>,
    ) -> RefreshResult {
        // The reload is where a `models.json` change becomes visible.
        let reloaded = load_models_config(self.models_path.as_deref());
        *self.config.lock().expect("model runtime config lock") =
            Arc::new(JsonValue::Object(reloaded));
        let mut errors = BTreeMap::new();
        match providers {
            Some(providers) => {
                let mut seen: Vec<String> = Vec::new();
                for provider_id in providers {
                    if seen.contains(provider_id) {
                        continue;
                    }
                    seen.push(provider_id.clone());
                    self.recompose_provider(provider_id);
                    if let Err(error) = self.refresh_provider_availability(provider_id).await {
                        if !errors.contains_key(provider_id) {
                            errors.insert(provider_id.clone(), error);
                        }
                    }
                }
                self.update_model_snapshot();
            }
            None => {
                self.rebuild_providers();
                let _ = self.queue_availability_refresh().await;
            }
        }
        RefreshResult {
            aborted: false,
            errors,
        }
    }

    /// `registerNativeProvider`: a compiled provider, which replaces any extension registration.
    pub fn register_native_provider(&self, provider: Provider) -> Result<(), String> {
        if provider.id.trim().is_empty() {
            return Err("Provider id must not be empty.".to_owned());
        }
        let provider_id = provider.id.clone();
        let status = self
            .composer
            .configured_auth_status(self.config_provider(&provider_id).as_ref(), None);
        let auth_type = if provider.auth.oauth.is_some() && provider.auth.api_key.is_none() {
            AuthCheckType::OAuth
        } else {
            AuthCheckType::ApiKey
        };
        self.extension_providers
            .lock()
            .expect("extension providers lock")
            .remove(&provider_id);
        self.native_extension_providers
            .lock()
            .expect("native providers lock")
            .insert(provider_id.clone(), Arc::new(provider));
        self.recompose_provider(&provider_id);
        self.update_model_snapshot();
        self.mark_provisionally_configured(&provider_id, status.as_ref(), auth_type);
        Ok(())
    }

    /// `registerProvider`: an extension's provider registration.
    ///
    /// The incoming registration is validated on its own first, so a broken re-registration throws without
    /// touching what is stored, and a defined member merges over the previous registration while an absent
    /// one leaves it.
    pub fn register_provider(&self, provider_id: &str, config: JsonValue) -> Result<(), String> {
        let base = self.compose_base(provider_id);
        let stored = self.config_provider(provider_id);
        let previous = self
            .extension_providers
            .lock()
            .expect("extension providers lock")
            .get(provider_id)
            .cloned();
        self.composer
            .validate(provider_id, base.as_deref(), stored.as_ref(), Some(&config))?;
        self.native_extension_providers
            .lock()
            .expect("native providers lock")
            .remove(provider_id);
        let mut effective = previous.unwrap_or_else(|| JsonValue::Object(JsonObject::new()));
        if let JsonValue::Object(incoming) = &config
            && let JsonValue::Object(existing) = &mut effective
        {
            for (key, value) in incoming.iter() {
                // A member set to `undefined` in JavaScript is absent, which a caller writes as a missing
                // key; the merge rule is that a defined value wins.
                if !value.is_null() {
                    existing.insert(key, value.clone());
                }
            }
        }
        self.extension_providers
            .lock()
            .expect("extension providers lock")
            .insert(provider_id.to_owned(), effective.clone());
        self.recompose_provider(provider_id);
        self.update_model_snapshot();
        let status = self
            .composer
            .configured_auth_status(stored.as_ref(), Some(&effective));
        let auth_type = if effective.get("oauth").is_some() && effective.get("apiKey").is_none() {
            AuthCheckType::OAuth
        } else {
            AuthCheckType::ApiKey
        };
        self.mark_provisionally_configured(provider_id, status.as_ref(), auth_type);
        Ok(())
    }

    /// The base provider a registration overlays: a native registration first, then a built-in.
    fn compose_base(&self, provider_id: &str) -> Option<Arc<Provider>> {
        let native = self
            .native_extension_providers
            .lock()
            .expect("native providers lock")
            .get(provider_id)
            .cloned();
        native.or_else(|| {
            self.builtins
                .lock()
                .expect("builtins lock")
                .get(provider_id)
                .cloned()
        })
    }

    /// `unregisterProvider`.
    pub fn unregister_provider(&self, provider_id: &str) {
        self.extension_providers
            .lock()
            .expect("extension providers lock")
            .remove(provider_id);
        self.native_extension_providers
            .lock()
            .expect("native providers lock")
            .remove(provider_id);
        self.recompose_provider(provider_id);
        self.update_model_snapshot();
    }

    /// `markProvisionallyConfigured`: mark a just-registered provider configured.
    ///
    /// Availability checks are asynchronous and initial model selection reads the snapshot before they
    /// finish. A real check result is never overwritten, which is the original's `if (!auth.get(...))`.
    fn mark_provisionally_configured(
        &self,
        provider_id: &str,
        status: Option<&AuthStatus>,
        auth_type: AuthCheckType,
    ) {
        let mut snapshot = self.snapshot.lock().expect("snapshot lock");
        if !snapshot.has_stored(provider_id) && !status.is_some_and(|status| status.configured) {
            return;
        }
        snapshot.mark_configured(provider_id);
        if snapshot.auth.get(provider_id).is_none_or(Option::is_none) {
            snapshot.auth.insert(
                provider_id.to_owned(),
                Some(AuthCheck {
                    source: Some("configured provider".to_owned()),
                    kind: auth_type,
                }),
            );
        }
        snapshot.recompute_available();
    }

    /// `registerVirtualModel`.
    ///
    /// Three rules: a blank provider or id is refused, an id that belongs to a physical model of that
    /// provider is refused, and re-registering replaces. A provider of only virtual models is marked
    /// configured immediately, because session restore checks auth before the next refresh lands.
    pub fn register_virtual_model(
        &self,
        provider_id: &str,
        registration: VirtualModelRegistration,
    ) -> Result<(), String> {
        if provider_id.trim().is_empty() || registration.id.trim().is_empty() {
            return Err("Virtual model provider and id must not be empty.".to_owned());
        }
        if let Some(existing) = self.get_model(provider_id, &registration.id)
            && !is_virtual_model(&AnyModel::Chat(existing))
        {
            return Err(format!(
                "Virtual model {provider_id}/{} conflicts with a physical model.",
                registration.id
            ));
        }
        let id = registration.id.clone();
        self.virtual_models
            .lock()
            .expect("virtual models lock")
            .entry(provider_id.to_owned())
            .or_default()
            .insert(id, registration);
        let has_provider = self.recompose_provider(provider_id).is_some();
        if !has_provider && !self.has_configured_auth(provider_id) {
            let mut snapshot = self.snapshot.lock().expect("snapshot lock");
            snapshot.auth.insert(
                provider_id.to_owned(),
                Some(AuthCheck {
                    source: Some("virtual".to_owned()),
                    kind: AuthCheckType::ApiKey,
                }),
            );
            snapshot.mark_configured(provider_id);
        }
        self.update_model_snapshot();
        Ok(())
    }

    /// `unregisterVirtualModel`: drop one, and the provider when it was the last.
    pub fn unregister_virtual_model(&self, provider_id: &str, id: &str) {
        {
            let mut virtual_models = self.virtual_models.lock().expect("virtual models lock");
            let Some(models) = virtual_models.get_mut(provider_id) else {
                return;
            };
            if models.remove(id).is_none() {
                return;
            }
            if models.is_empty() {
                virtual_models.remove(provider_id);
            }
        }
        self.recompose_provider(provider_id);
        self.update_model_snapshot();
    }

    /// `resolveModel`: route a virtual model's request to a physical one.
    ///
    /// Three refusals, each naming what was wrong: not registered, routed to something that is not a
    /// physical model, and routed to a provider with no credentials. The level is clamped to the target,
    /// which keeps a router from asking for a level the model does not offer.
    pub async fn resolve_model(
        &self,
        model: &Model,
        messages: &[dpi_ai_core::message::Message],
        reason: ModelRouteReason,
        thinking_level: ModelThinkingLevel,
        failed: Option<&dpi_ai_core::message::AssistantMessage>,
    ) -> Result<VirtualRoute, String> {
        let name = format!("Virtual model {}/{}", model.provider.as_str(), model.id);
        let router = self
            .virtual_models
            .lock()
            .expect("virtual models lock")
            .get(model.provider.as_str())
            .and_then(|models| models.get(&model.id))
            .map(|entry| Arc::clone(&entry.route));
        let Some(router) = router else {
            return Err(format!("{name} is not registered."));
        };
        let latest = find_latest_response(messages);
        let previous_model = latest
            .as_ref()
            .and_then(|message| self.get_physical_model(message.provider.as_str(), &message.model));
        let failed_model = failed
            .and_then(|message| self.get_physical_model(message.provider.as_str(), &message.model));
        let request = VirtualRouteRequest {
            model: model.clone(),
            thinking_level,
            reason,
            previous: previous_model.map(|model| {
                (
                    model,
                    latest.as_ref().and_then(|latest| latest.thinking_level),
                )
            }),
            failed: failed_model,
            messages: messages.to_vec(),
        };
        let route = router(&request);
        let target = self.get_physical_model(route.model.provider.as_str(), &route.model.id);
        let routed = format!(
            "{name} routed to {}/{}",
            route.model.provider.as_str(),
            route.model.id
        );
        let Some(target) = target else {
            return Err(format!("{routed}, which is not a physical model."));
        };
        if !self.has_configured_auth(target.provider.as_str()) {
            return Err(format!("{routed}, which has no credentials."));
        }
        Ok(VirtualRoute {
            thinking_level: dpi_ai::models::clamp_thinking_level(&target, route.thinking_level),
            model: target,
            state: route.state,
        })
    }

    /// `getPhysicalModel`: a catalog model that is not virtual.
    #[must_use]
    pub fn get_physical_model(&self, provider_id: &str, model_id: &str) -> Option<Model> {
        let model = self.get_model(provider_id, model_id)?;
        (!is_virtual_model(&AnyModel::Chat(model.clone()))).then_some(model)
    }
}

/// Increments a counter behind its lock and answers the new value.
fn bump(counter: &Mutex<u64>, what: &str) -> u64 {
    let mut value = counter.lock().unwrap_or_else(|error| {
        // A poisoned counter is a counter; the alternative is refusing every later credential change.
        let _ = what;
        error.into_inner()
    });
    *value += 1;
    *value
}

/// `findLatestResponse`: the last successful assistant message.
///
/// A failed or aborted response is skipped: it names the model that *failed*, and a router that treated it
/// as "previous" would stay on a broken route.
fn find_latest_response(
    messages: &[dpi_ai_core::message::Message],
) -> Option<dpi_ai_core::message::AssistantMessage> {
    for message in messages.iter().rev() {
        if let dpi_ai_core::message::Message::Assistant(assistant) = message
            && !matches!(
                assistant.stop_reason,
                StopReason::Error | StopReason::Aborted
            )
        {
            return Some(assistant.clone());
        }
    }
    None
}

/// A chat model from a provider's `AnyModel`, or `None` for another type.
fn chat_model(model: &AnyModel) -> Option<Model> {
    match model {
        AnyModel::Chat(chat) => Some(chat.clone()),
        AnyModel::Image(_) | AnyModel::Classifier(_) => None,
    }
}

/// `models.json`, as this module reads it: the provider map plus the load error, both as one object.
///
/// `crate::model_config::ModelConfig` is the ported loader. This turns its two answers into the object
/// shape the runtime reads (`providers` and an `__error` member), so `provider_ids` and
/// `config_provider` stay the original's expressions instead of two bespoke accessors.
fn load_models_config(path: Option<&str>) -> JsonObject {
    let config = crate::model_config::ModelConfig::load(path.map(std::path::Path::new));
    let mut object = JsonObject::new();
    if let Some(error) = config.error() {
        object.insert("__error", error.to_owned());
    }
    let mut providers = JsonObject::new();
    for provider_id in config.provider_ids() {
        if let Some(provider) = config.provider(provider_id) {
            providers.insert(provider_id, provider.clone());
        }
    }
    object.insert("providers", JsonValue::Object(providers));
    object
}

/// `config.baseUrl.replace(/\/v1\/?$/u, "")`: a gateway URL without its api suffix.
///
/// Written out rather than delegated because the original is a regex anchored at the end: only a
/// literal `/v1` or `/v1/` suffix is removed, and a URL ending in `/v10` or `/v1/beta` keeps all of
/// it. A trailing slash after `/v1` counts, so both `/v1` and `/v1/` go.
fn strip_trailing_v1(base_url: &str) -> String {
    let trimmed = base_url
        .strip_suffix("/v1/")
        .or_else(|| base_url.strip_suffix("/v1"))
        .unwrap_or(base_url);
    trimmed.to_string()
}

#[cfg(test)]
mod process_auth_tests {
    use super::*;

    #[tokio::test]
    async fn environment_credentials_are_available_and_resolved() {
        let provider = Provider::create(CreateProviderOptions {
            id: "env-test".to_owned(),
            name: None,
            models: vec![AnyModel::Chat(Model {
                id: "test".to_owned(),
                provider: "env-test".into(),
                ..Model::default()
            })],
            auth: ProviderAuth {
                api_key: Some(Arc::new(EnvApiKeyAuth::new(
                    "test",
                    vec!["PATH".to_owned()],
                ))),
                oauth: None,
            },
            api: ApiImplementations::Single(Arc::new(unrouted_streams())),
            classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
        })
        .expect("provider");
        let runtime = ModelRuntime::build(
            ModelRuntimeOptions {
                models_path: Some(None),
                ..Default::default()
            },
            ".",
            vec![Arc::new(provider)],
            Arc::new(PassthroughComposer),
        );
        runtime.rebuild_providers();
        assert!(runtime.check_auth("env-test").await.is_some());
        assert_eq!(runtime.get_available(Some("env-test")).await.len(), 1);
        let auth = runtime
            .get_auth(
                AuthTarget::Provider("env-test"),
                AuthResolutionOverrides::default(),
            )
            .await
            .expect("resolution")
            .expect("credential");
        assert!(auth.auth.api_key.is_some());
    }
}

/// The `(sub)` marker's lookup, for a provider the built-in table does not hold.
///
/// The footer asks [`ModelRuntime::is_using_subscription`], which reads the *composed* provider: an
/// extension's registration lands there through `register_native_provider`/`register_provider`, so its
/// `auth.oauth.isSubscription` reaches the marker exactly like a built-in's.
#[cfg(test)]
mod subscription_tests {
    use super::*;
    use dpi_ai::auth::{
        AuthInteraction, Credential, InMemoryCredentialStore, LoginOptions, ModelAuth, OAuthAuth,
        OAuthToken, SetCredential,
    };
    use dpi_ai::provider_registry::ClassifierImplementations;
    use dpi_ai_core::JsNumber;

    struct SubscriptionOAuth;

    #[async_trait::async_trait]
    impl OAuthAuth for SubscriptionOAuth {
        fn name(&self) -> &str {
            "Subscription"
        }

        fn is_subscription(&self) -> bool {
            true
        }

        async fn login(
            &self,
            _interaction: &dyn AuthInteraction,
            _options: Option<&LoginOptions>,
        ) -> Result<OAuthToken, ModelsError> {
            Ok(OAuthToken {
                refresh: "zz-refresh".to_owned(),
                access: "zz-access".to_owned(),
                expires: JsNumber::new(4_111_111_111_111.0),
                extra: dpi_ai_core::Extra::default(),
            })
        }

        async fn refresh(
            &self,
            token: &OAuthToken,
            _signal: &Signal,
        ) -> Result<OAuthToken, ModelsError> {
            Ok(token.clone())
        }

        async fn to_auth(&self, _token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
            Ok(ModelAuth::default())
        }
    }

    #[tokio::test]
    async fn an_extension_registered_oauth_subscription_provider_is_marked() {
        let store = Arc::new(InMemoryCredentialStore::new());
        store
            .modify(
                "zzsub",
                &SetCredential {
                    credential: Credential::OAuth {
                        refresh: "zz-refresh".to_owned(),
                        access: "zz-access".to_owned(),
                        expires: JsNumber::new(4_111_111_111_111.0),
                        extra: dpi_ai_core::Extra::default(),
                    },
                },
            )
            .await
            .expect("the credential is stored");
        let provider = Provider::create(CreateProviderOptions {
            id: "zzsub".to_owned(),
            name: Some("ZZ Sub".to_owned()),
            models: vec![AnyModel::Chat(Model {
                id: "zz-1".to_owned(),
                provider: "zzsub".into(),
                ..Model::default()
            })],
            auth: ProviderAuth {
                api_key: None,
                oauth: Some(Arc::new(SubscriptionOAuth)),
            },
            api: ApiImplementations::Single(Arc::new(unrouted_streams())),
            classifiers: ClassifierImplementations::empty(),
        })
        .expect("the provider is valid");
        let runtime = ModelRuntime::build(
            ModelRuntimeOptions {
                credentials: Some(Arc::clone(&store) as Arc<dyn CredentialStore>),
                models_path: Some(None),
                refresh_on_create: false,
                ..ModelRuntimeOptions::default()
            },
            ".",
            Vec::new(),
            Arc::new(PassthroughComposer),
        );
        runtime
            .register_native_provider(provider)
            .expect("an extension-registered provider is accepted");
        let _ = runtime
            .refresh(Some(&["zzsub".to_owned()]), Some(false))
            .await;

        assert!(
            runtime.is_using_oauth("zzsub"),
            "the stored OAuth credential must classify the extension provider as OAuth"
        );
        assert!(
            runtime.is_using_subscription("zzsub"),
            "the composed provider's auth.oauth.isSubscription must reach the footer's marker"
        );
    }
}
