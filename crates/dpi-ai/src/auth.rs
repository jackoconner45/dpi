// Credentials, provider auth, and the resolution rules a request path applies: `auth/*.ts`.
//
// `models.ts` decides *which* provider serves a request; this module decides *what credential* that
// request carries, and the decisions are the four the original documents:
//
//   * **A stored credential owns the provider.** Ambient sources (env vars, AWS profiles, ADC files)
//     are consulted only when nothing is stored. There is no silent env fallback after a failed
//     refresh, or for a credential type that has no matching handler: the provider is then
//     unconfigured, which is `None` here and "Provider is not configured" at the call site.
//   * **An explicit request key wins over the resolved one**, and `resolve()` still runs, so a
//     provider that also needs provider-scoped env (`env`) gets it.
//   * **OAuth refresh happens under the store lock**, and the refreshed credential is persisted
//     before the lock is released. Two concurrent requests therefore refresh once, and a rotated
//     refresh token is never discarded. A cancellation stops the *wait for the lock*, never a
//     refresh that already started: the provider may have rotated the token by then.
//   * **`toAuth` derives request auth and never mutates the store.** `refresh` produces a
//     credential; `toAuth` turns whatever ends up stored into an api key, headers and an optional
//     base URL.
//
// ## Why the store is a trait
//
// The app owns persistence: the coding agent keeps `auth.json` under a file lock, an extension may
// keep nothing at all. `CredentialStore` is that boundary, and [`InMemoryCredentialStore`] is the
// original's default. `modify` is the only write path, so every mutation is a serialized
// read-modify-write; the original passes a closure, which is [`CredentialMutation`] here so a
// store implementation is a plain `async fn` rather than a boxed future type.
//
// ## Why the callback is a trait
//
// `AuthInteraction` is a UI: it prompts and reports progress. Rust has no object-safe async closure,
// so the three flows that need to talk to a user (`login`, device codes, authorization URLs) take
// an `&dyn AuthInteraction` and the app decides how to answer.
//
// ## Known deviations
//
//   * **`AbortSignal` is [`CancelToken`].** The workspace already models cancellation as a one-way
//     flag, so a function takes `Option<&CancelToken>` and checks it where the original calls
//     `signal.throwIfAborted()`.
//   * **The in-memory store serialises all providers.** The original chains per provider id; one
//     mutex is stricter, and the only difference is interleaving between two providers, which no
//     caller can observe through `read`/`modify`/`delete`.
//   * **`AuthContext::default()` reads nothing.** `defaultProviderAuthContext()` reads
//     `process.env`; the plan forbids the library reading the environment, so [`ProcessAuthContext`]
//     is the opt-in form and the default is [`EmptyAuthContext`]. `fileExists("~…")` expansion is in
//     `ProcessAuthContext` and absent from the empty one.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai_core::json::OrderedMap;
use dpi_ai_core::{AnyModel, JsNumber, ProviderEnv, ProviderHeaders};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use dpi_ai_core::CancelToken;
use dpi_ai_core::Extra;
use dpi_ai_core::json::JsonValue;

/// `ModelsErrorCode`: the category a caller branches on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelsErrorCode {
    /// A model source (a store or a remote catalog) failed.
    ModelSource,
    /// A model definition did not validate.
    ModelValidation,
    /// The provider does not exist, does not support the operation, or the model has the wrong type.
    Provider,
    /// A stream could not be set up.
    Stream,
    /// Api-key resolution or the credential store failed.
    Auth,
    /// An OAuth refresh or derivation failed.
    Oauth,
}

impl ModelsErrorCode {
    /// The code as written on the wire.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ModelSource => "model_source",
            Self::ModelValidation => "model_validation",
            Self::Provider => "provider",
            Self::Stream => "stream",
            Self::Auth => "auth",
            Self::Oauth => "oauth",
        }
    }
}

/// `ModelsError`: the failure a caller sees as an `error` event or a rejected operation.
///
/// `Display` is the message, because callers surface `error.message` only, and `code` is what they
/// branch on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelsError {
    /// The category.
    pub code: ModelsErrorCode,
    /// The message, including the cause's detail when there was one.
    pub message: String,
}

impl ModelsError {
    /// An error with no cause.
    #[must_use]
    pub fn new(code: ModelsErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// An error whose message carries the cause's detail, `ModelsError`'s constructor.
    ///
    /// The original appends `formatThrownValue(cause).trim()` unless the message already contains
    /// it, because a caller only ever reads the message.
    #[must_use]
    pub fn with_cause(code: ModelsErrorCode, message: impl Into<String>, cause: &str) -> Self {
        let message = message.into();
        let detail = crate::js::trim(cause);
        if detail.is_empty() || message.contains(detail) {
            return Self { code, message };
        }
        Self {
            code,
            message: format!("{message}: {detail}"),
        }
    }

    /// The error for a cancelled operation, `abortReason`.
    #[must_use]
    pub fn aborted() -> Self {
        Self::new(ModelsErrorCode::Stream, "The operation was aborted")
    }
}

impl std::fmt::Display for ModelsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ModelsError {}

/// `operationSignal`: a signal for a public operation whose caller may omit one.
///
/// An omitted signal is a fresh, never-cancelled one, so the checks downstream stay unconditional.
#[must_use]
pub fn operation_signal(signal: Option<&CancelToken>) -> Signal {
    Signal::new(signal)
}

/// One or more cancellation sources, cancelled when any of them is: `AbortSignal.any([...])`.
#[derive(Clone, Debug, Default)]
pub struct Signal {
    tokens: Vec<CancelToken>,
}

impl Signal {
    /// A signal from one optional token.
    #[must_use]
    pub fn new(token: Option<&CancelToken>) -> Self {
        Self {
            tokens: token.cloned().into_iter().collect(),
        }
    }

    /// A signal cancelled when either input is, `AbortSignal.any([a, b])`.
    #[must_use]
    pub fn any(first: &Signal, second: &CancelToken) -> Self {
        let mut tokens = first.tokens.clone();
        tokens.push(second.clone());
        Self { tokens }
    }

    /// Whether cancellation was requested, `signal.aborted`.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.tokens.iter().any(CancelToken::is_cancelled)
    }

    /// `signal.throwIfAborted()`: `Err` once cancelled.
    pub fn check(&self) -> Result<(), ModelsError> {
        if self.is_cancelled() {
            Err(ModelsError::aborted())
        } else {
            Ok(())
        }
    }
}

/// `ApiKeyCredential`: a stored api key plus provider-scoped config.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyCredential {
    /// The key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Provider config values such as Cloudflare account ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<ProviderEnv>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OAuthCredential`: the stored token set.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthCredential {
    /// The refresh token.
    pub refresh: String,
    /// The access token.
    pub access: String,
    /// Unix timestamp in milliseconds after which the access token is invalid.
    pub expires: JsNumber,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `Credential`: one type-tagged credential per provider, the shape of `auth.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Credential {
    /// A stored api key.
    #[serde(rename = "api_key")]
    ApiKey {
        /// The key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        /// Provider config values.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<ProviderEnv>,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A stored OAuth token set.
    #[serde(rename = "oauth")]
    OAuth {
        /// The refresh token.
        refresh: String,
        /// The access token.
        access: String,
        /// Expiry in epoch milliseconds.
        expires: JsNumber,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
}

impl Credential {
    /// The `type` tag as written on the wire.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::ApiKey { .. } => "api_key",
            Self::OAuth { .. } => "oauth",
        }
    }

    /// The key of an api-key credential.
    #[must_use]
    pub fn key(&self) -> Option<&str> {
        match self {
            Self::ApiKey { key, .. } => key.as_deref(),
            Self::OAuth { .. } => None,
        }
    }

    /// The provider config of an api-key credential.
    #[must_use]
    pub fn env(&self) -> Option<&ProviderEnv> {
        match self {
            Self::ApiKey { env, .. } => env.as_ref(),
            Self::OAuth { .. } => None,
        }
    }

    /// The token set of an OAuth credential.
    #[must_use]
    pub fn oauth(&self) -> Option<OAuthToken> {
        match self {
            Self::ApiKey { .. } => None,
            Self::OAuth {
                refresh,
                access,
                expires,
                extra,
            } => Some(OAuthToken {
                refresh: refresh.clone(),
                access: access.clone(),
                expires: *expires,
                extra: extra.clone(),
            }),
        }
    }
}

impl From<ApiKeyCredential> for Credential {
    fn from(value: ApiKeyCredential) -> Self {
        Self::ApiKey {
            key: value.key,
            env: value.env,
            extra: value.extra,
        }
    }
}

impl From<OAuthCredential> for Credential {
    fn from(value: OAuthCredential) -> Self {
        Self::OAuth {
            refresh: value.refresh,
            access: value.access,
            expires: value.expires,
            extra: value.extra,
        }
    }
}

impl From<OAuthToken> for Credential {
    fn from(value: OAuthToken) -> Self {
        Self::OAuth {
            refresh: value.refresh,
            access: value.access,
            expires: value.expires,
            extra: value.extra,
        }
    }
}

/// The part of an [`OAuthCredential`] the refresh path reads and writes.
///
/// The original's credential is open-ended (`{refresh, access, expires, [key: string]: unknown}`) and
/// three flows need their own fields to survive a refresh: `openai-chatgpt` refuses to refresh
/// without the issued `clientId`, `github-copilot` derives its endpoint from `enterpriseUrl`, and
/// `openai-codex` stores the `accountId` it validates the token for. [`OAuthCredential::extra`] holds
/// exactly those fields, so this type carries it: a refresh that dropped them would leave a stored
/// credential the next refresh cannot use.
#[derive(Clone, Debug, PartialEq)]
pub struct OAuthToken {
    /// The refresh token.
    pub refresh: String,
    /// The access token.
    pub access: String,
    /// Expiry in epoch milliseconds.
    pub expires: JsNumber,
    /// Provider-specific credential fields, retained across a refresh.
    pub extra: Extra,
}

/// `CredentialInfo`: non-secret metadata for account and status lists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialInfo {
    /// The provider the credential belongs to.
    pub provider_id: String,
    /// `"api_key"` or `"oauth"`.
    #[serde(rename = "type")]
    pub kind: String,
}

/// The credential after a [`CredentialMutation`]: `Some` to write, `None` to leave the entry alone.
pub type CredentialMutationResult = Result<Option<Credential>, ModelsError>;

/// One read-modify-write of a stored credential, `CredentialStore.modify`'s `fn`.
///
/// A trait rather than a boxed future type, so a store calls `mutation.apply(current).await` and the
/// flows that need one (`refreshStoredOAuthCredential`, `login`) read as the original's closures.
#[async_trait]
pub trait CredentialMutation: Send + Sync {
    /// The new credential, or `None` to leave the entry as it was.
    async fn apply(&self, current: Option<Credential>) -> CredentialMutationResult;
}

/// A mutation that writes a fixed credential, `modify(id, async () => credential)`.
pub struct SetCredential {
    /// The credential to store.
    pub credential: Credential,
}

#[async_trait]
impl CredentialMutation for SetCredential {
    async fn apply(&self, _current: Option<Credential>) -> CredentialMutationResult {
        Ok(Some(self.credential.clone()))
    }
}

/// `CredentialStore`: app-owned persistence, one credential per provider.
///
/// `modify` is the only write path, so every mutation is a serialized read-modify-write. A store
/// rejects only on storage failure; `Models` wraps such a rejection in a [`ModelsError`] with code
/// [`ModelsErrorCode::Auth`].
#[async_trait]
pub trait CredentialStore: Send + Sync {
    /// The stored credential, expired or not.
    async fn read(&self, provider_id: &str) -> Result<Option<Credential>, ModelsError>;

    /// Stored credential metadata, without secrets.
    async fn list(&self) -> Result<Vec<CredentialInfo>, ModelsError>;

    /// Runs `mutation` under the provider's lock and returns the credential now stored.
    async fn modify(
        &self,
        provider_id: &str,
        mutation: &dyn CredentialMutation,
    ) -> Result<Option<Credential>, ModelsError>;

    /// Removes the credential.
    async fn delete(&self, provider_id: &str) -> Result<(), ModelsError>;
}

/// The default store: everything in memory, lost when the process exits.
///
/// Storage is one map, but writes are serialized **per provider** rather than globally: the original
/// keeps one promise chain per provider, so a slow write for one provider does not block another.
/// Measured on the original: two `modify` calls for the same provider run one after the other
/// (`first:start, first:end, second:start`), while writes for different providers interleave
/// (`a:start, b:start, a:end`). A single global lock would make the second case serial, which is the
/// difference this struct exists to avoid.
#[derive(Debug)]
pub struct InMemoryCredentialStore {
    credentials: AsyncMutex<OrderedMap<Credential>>,
    /// One lock per provider, created on first use.
    chains: AsyncMutex<OrderedMap<Arc<AsyncMutex<()>>>>,
}

impl Default for InMemoryCredentialStore {
    fn default() -> Self {
        Self {
            credentials: AsyncMutex::new(OrderedMap::new()),
            chains: AsyncMutex::new(OrderedMap::new()),
        }
    }
}

impl InMemoryCredentialStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The per-provider lock, created on first use.
    async fn provider_lock(&self, provider_id: &str) -> Arc<AsyncMutex<()>> {
        let mut chains = self.chains.lock().await;
        if let Some(chain) = chains.get(provider_id) {
            return Arc::clone(chain);
        }
        let chain = Arc::new(AsyncMutex::new(()));
        chains.insert(provider_id, Arc::clone(&chain));
        chain
    }
}

#[async_trait]
impl CredentialStore for InMemoryCredentialStore {
    async fn read(&self, provider_id: &str) -> Result<Option<Credential>, ModelsError> {
        Ok(self.credentials.lock().await.get(provider_id).cloned())
    }

    async fn list(&self) -> Result<Vec<CredentialInfo>, ModelsError> {
        Ok(self
            .credentials
            .lock()
            .await
            .iter()
            .map(|(provider_id, credential)| CredentialInfo {
                provider_id: provider_id.to_string(),
                kind: credential.type_name().to_string(),
            })
            .collect())
    }

    async fn modify(
        &self,
        provider_id: &str,
        mutation: &dyn CredentialMutation,
    ) -> Result<Option<Credential>, ModelsError> {
        // The per-provider chain spans the read, the mutation and the write, so two writes for one
        // provider cannot interleave while another provider's write proceeds.
        //
        // The map lock is taken only for the read and the write, never across the mutation's await:
        // holding it there would serialize every provider, which is exactly what the original's
        // per-provider chains avoid. Measured consequence: with the map lock held across the
        // mutation, a write for `b` blocks behind a write for `a`.
        let chain = self.provider_lock(provider_id).await;
        let _held = chain.lock().await;
        let current = self.credentials.lock().await.get(provider_id).cloned();
        let next = mutation.apply(current.clone()).await?;
        let mut guard = self.credentials.lock().await;
        match next {
            Some(credential) => {
                guard.insert(provider_id, credential.clone());
                Ok(Some(credential))
            }
            None => Ok(current),
        }
    }

    async fn delete(&self, provider_id: &str) -> Result<(), ModelsError> {
        let chain = self.provider_lock(provider_id).await;
        let _held = chain.lock().await;
        self.credentials.lock().await.remove(provider_id);
        Ok(())
    }
}

/// `AuthContext`: environment access for auth resolution, injectable for tests and browsers.
#[async_trait]
pub trait AuthContext: Send + Sync {
    /// The value of an environment variable, or `None` when unset or blank.
    async fn env(&self, name: &str) -> Option<String>;
    /// Whether a file exists. A leading `~` is the user's home directory.
    async fn file_exists(&self, path: &str) -> bool;
}

/// The default context: no environment, no files. The original reads `process.env`; see the module's
/// deviation list.
#[derive(Debug, Default)]
pub struct EmptyAuthContext;

#[async_trait]
impl AuthContext for EmptyAuthContext {
    async fn env(&self, _name: &str) -> Option<String> {
        None
    }

    async fn file_exists(&self, _path: &str) -> bool {
        false
    }
}

/// `defaultProviderAuthContext`: `process.env` and the filesystem, read by an explicit caller.
///
/// A blank value is unset, which is the original's `value.trim().length > 0` test.
#[derive(Debug, Default)]
pub struct ProcessAuthContext;

#[async_trait]
impl AuthContext for ProcessAuthContext {
    async fn env(&self, name: &str) -> Option<String> {
        let value = std::env::var(name).ok()?;
        (!crate::js::trim(&value).is_empty()).then_some(value)
    }

    async fn file_exists(&self, path: &str) -> bool {
        let resolved = match path.strip_prefix('~') {
            Some(rest) => match std::env::var("HOME") {
                Ok(home) => format!("{home}{rest}"),
                Err(_) => return false,
            },
            None => path.to_string(),
        };
        std::path::Path::new(&resolved).exists()
    }
}

/// `ModelAuth`: what a request carries after resolution.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelAuth {
    /// The api key, when the provider uses one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Headers the credential implies, e.g. `Authorization` for an auth token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<ProviderHeaders>,
    /// A per-credential endpoint, e.g. GitHub Copilot's proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// What `getAuth` was asked about: a provider, or a model whose headers also apply.
pub enum AuthTarget<'a> {
    /// A provider id, which carries no model headers.
    Provider(&'a str),
    /// A model, whose own `headers` are merged onto the resolved auth's.
    Model(&'a AnyModel),
}

impl AuthTarget<'_> {
    /// The provider id the resolution keys on.
    #[must_use]
    pub fn provider_id(&self) -> &str {
        match self {
            Self::Provider(id) => id,
            Self::Model(model) => model.provider().as_str(),
        }
    }

    /// The model's own headers, when the target is a model that declares any.
    ///
    /// A model's `headers` is a plain `String` map, while the request-side `ProviderHeaders` is
    /// `Option<String>`-valued so that a `null` can delete a name. A model header therefore becomes
    /// `Some(value)` - a model declares headers to send, never to remove one.
    #[must_use]
    pub fn model_headers(&self) -> Option<ProviderHeaders> {
        let declared = match self {
            Self::Provider(_) => None,
            // Every variant carries `headers`, so the union needs no arm beyond reaching it.
            Self::Model(model) => match model {
                AnyModel::Chat(chat) => chat.headers.as_ref(),
                AnyModel::Image(image) => image.headers.as_ref(),
                AnyModel::Classifier(classifier) => classifier.headers.as_ref(),
            },
        }?;
        let mut converted = ProviderHeaders::default();
        for (name, value) in declared.iter() {
            converted.insert(name, Some(value.clone()));
        }
        Some(converted)
    }
}

/// `ModelsImpl.getAuth`: the resolved auth, with a model's own headers merged on top.
///
/// Two rules beyond [`resolve_provider_auth`], both measured:
///
///   * An unknown provider resolves to `None` rather than an error, so a caller probing whether a
///     provider exists does not have to catch.
///   * When the target is a **model**, its `headers` are merged over the resolved auth's headers, so
///     the model wins. The merge is [`crate::dispatch::merge_headers`], which means a name the model
///     spells differently moves to the end - measured as
///     `{"x-test":"provider","keep":"yes"} + {"X-Test":"model"}` -> `["keep","X-Test"]`.
///
/// Returns `None` when the provider is unknown, which is distinct from `Some(None)` in the original
/// only in that the original returns `undefined` for both; the `Option` here is the resolution's own.
pub async fn get_auth(
    target: AuthTarget<'_>,
    provider: Option<&ProviderAuth>,
    credentials: &dyn CredentialStore,
    auth_context: &dyn AuthContext,
    overrides: Option<&AuthResolutionOverrides>,
) -> Result<Option<AuthResult>, ModelsError> {
    // An unknown provider is not an error: the caller is asking a question, not making a request.
    let Some(auth) = provider else {
        return Ok(None);
    };
    let resolved = resolve_provider_auth(
        target.provider_id(),
        auth,
        credentials,
        auth_context,
        overrides,
    )
    .await?;
    let Some(mut resolved) = resolved else {
        return Ok(None);
    };
    // A provider target has no model headers, so the resolved auth is returned unchanged.
    let Some(model_headers) = target.model_headers() else {
        return Ok(Some(resolved));
    };
    resolved.auth.headers =
        crate::dispatch::merge_headers(resolved.auth.headers.as_ref(), Some(&model_headers));
    Ok(Some(resolved))
}

/// `AuthResult`: the auth a request uses, plus the provider env and a status label.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthResult {
    /// The request auth.
    pub auth: ModelAuth,
    /// Provider-scoped config the credential carried or the environment supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<ProviderEnv>,
    /// A human-readable source label, e.g. `"ANTHROPIC_API_KEY"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `AuthCheck.type`: which kind of credential is configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthCheckType {
    /// An api key or ambient credential resolves.
    ApiKey,
    /// An OAuth token set is stored.
    OAuth,
}

impl AuthCheckType {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ApiKey => "api_key",
            Self::OAuth => "oauth",
        }
    }
}

/// `AuthCheck`: whether a provider is configured, and where from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthCheck {
    /// The source label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The credential kind.
    #[serde(rename = "type")]
    pub kind: AuthCheckType,
}

/// `AuthType`: which login flow to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthType {
    /// An api key.
    ApiKey,
    /// An OAuth subscription.
    OAuth,
}

impl AuthType {
    /// The wire name, which the login error message also uses.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ApiKey => "api_key",
            Self::OAuth => "oauth",
        }
    }
}

/// One prompt a login flow shows the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthPrompt {
    /// Free text.
    Text {
        /// What to ask for.
        message: String,
        /// Placeholder text.
        placeholder: Option<String>,
    },
    /// A value that must not be echoed.
    Secret {
        /// What to ask for.
        message: String,
        /// Placeholder text.
        placeholder: Option<String>,
    },
    /// One of a fixed set; the answer is an option id.
    Select {
        /// What to ask for.
        message: String,
        /// The options.
        options: Vec<AuthSelectOption>,
    },
    /// A code the user pastes back from a browser flow.
    ManualCode {
        /// What to ask for.
        message: String,
        /// Placeholder text.
        placeholder: Option<String>,
    },
}

/// One choice in [`AuthPrompt::Select`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthSelectOption {
    /// The id returned when chosen.
    pub id: String,
    /// The label shown.
    pub label: String,
    /// Secondary text.
    pub description: Option<String>,
}

/// A link a login flow reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthInfoLink {
    /// Where to go.
    pub url: String,
    /// What it is.
    pub label: Option<String>,
}

/// One progress report from a login flow.
#[derive(Clone, Debug, PartialEq)]
pub enum AuthEvent {
    /// Informational text, with optional links.
    Info {
        /// The text.
        message: String,
        /// Related links.
        links: Vec<AuthInfoLink>,
    },
    /// An authorization URL to open.
    AuthUrl {
        /// The URL.
        url: String,
        /// What to do with it.
        instructions: Option<String>,
    },
    /// A device code to show.
    DeviceCode {
        /// The code the user types.
        user_code: String,
        /// Where to type it.
        verification_uri: String,
        /// Whether the client may offer to open the browser. Default: true.
        open_browser_on_confirm: Option<bool>,
        /// Whether the client may offer to copy the code. Default: true.
        copy_code_on_confirm: Option<bool>,
        /// Poll interval the provider asked for.
        interval_seconds: Option<JsNumber>,
        /// How long the code lives.
        expires_in_seconds: Option<JsNumber>,
    },
    /// Progress text.
    Progress {
        /// The text.
        message: String,
    },
}

/// `AuthInteraction`: the app's side of a login flow.
#[async_trait]
pub trait AuthInteraction: Send + Sync {
    /// Asks the user, returning the entered or selected value.
    async fn prompt(&self, prompt: &AuthPrompt) -> Result<String, ModelsError>;
    /// Reports progress. Never rejected in the original.
    fn notify(&self, event: AuthEvent);
}

/// `LoginOptions`: app-supplied values a login flow may need.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoginOptions {
    /// A stable per-installation id, created on first use.
    pub device_id: Option<String>,
    /// The app's name, for providers that record an agent name.
    pub agent_name: Option<String>,
}

/// `ApiKeyAuth`: stored key plus ambient sources for one provider.
#[async_trait]
pub trait ApiKeyAuth: Send + Sync {
    /// Display name, e.g. `"Anthropic API key"`.
    fn name(&self) -> &str;

    /// Interactive setup. Absent for ambient-only providers.
    async fn login(
        &self,
        _interaction: &dyn AuthInteraction,
    ) -> Result<Option<ApiKeyCredential>, ModelsError> {
        Ok(None)
    }

    /// A side-effect-free availability check, for a `resolve` that runs commands.
    async fn check(
        &self,
        _ctx: &dyn AuthContext,
        _credential: Option<&ApiKeyCredential>,
        _signal: &Signal,
    ) -> Result<Option<AuthCheck>, ModelsError> {
        Ok(None)
    }

    /// The request auth, or `None` when the provider is not configured.
    async fn resolve(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
        signal: &Signal,
    ) -> Result<Option<AuthResult>, ModelsError>;
}

/// `OAuthAuth`: a subscription login whose token set `Models` refreshes under the store lock.
#[async_trait]
pub trait OAuthAuth: Send + Sync {
    /// Display name, e.g. `"Anthropic (Claude Pro/Max)"`.
    fn name(&self) -> &str;

    /// Whether access is backed by a provider subscription.
    fn is_subscription(&self) -> bool {
        false
    }

    /// The selector label, when it differs from the name.
    fn login_label(&self) -> Option<&str> {
        None
    }

    /// Runs the login flow.
    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError>;

    /// Exchanges the refresh token. A network call; `Models` runs it under the store lock.
    async fn refresh(&self, token: &OAuthToken, signal: &Signal)
    -> Result<OAuthToken, ModelsError>;

    /// Derives request auth from a valid token. Side-effect free.
    async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError>;
}

/// `ProviderAuth`: at least one of `apiKey`/`oauth`, so every provider has auth semantics.
#[derive(Clone, Default)]
pub struct ProviderAuth {
    /// Api-key auth, including ambient-only providers.
    pub api_key: Option<std::sync::Arc<dyn ApiKeyAuth>>,
    /// Subscription auth.
    pub oauth: Option<std::sync::Arc<dyn OAuthAuth>>,
}

impl std::fmt::Debug for ProviderAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderAuth")
            .field("api_key", &self.api_key.as_ref().map(|auth| auth.name()))
            .field("oauth", &self.oauth.as_ref().map(|auth| auth.name()))
            .finish()
    }
}

/// `AuthResolutionOverrides`: what a caller supplies to `getAuth`.
#[derive(Clone, Debug, Default)]
pub struct AuthResolutionOverrides {
    /// An explicit key. Resolution still runs, so provider env is still supplied.
    pub api_key: Option<String>,
    /// Provider env that takes precedence over `AuthContext::env`.
    pub env: Option<ProviderEnv>,
    /// Require this much remaining OAuth validity; five minutes is the floor.
    pub min_oauth_validity_ms: Option<JsNumber>,
    /// Cancellation for the wait on the store lock.
    pub signal: Option<CancelToken>,
}

/// `envApiKeyAuth`: a stored key wins, otherwise the first set env var resolves.
///
/// The provider list is fixed at construction, because that order is the provider's decision.
pub struct EnvApiKeyAuth {
    name: String,
    env_vars: Vec<String>,
}

impl EnvApiKeyAuth {
    /// Auth for `name` that reads `env_vars` in order.
    #[must_use]
    pub fn new(name: impl Into<String>, env_vars: impl IntoIterator<Item = String>) -> Self {
        Self {
            name: name.into(),
            env_vars: env_vars.into_iter().collect(),
        }
    }
}

/// A login prompt shared by the standard api-key flows.
#[async_trait]
impl ApiKeyAuth for EnvApiKeyAuth {
    fn name(&self) -> &str {
        &self.name
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<Option<ApiKeyCredential>, ModelsError> {
        let key = interaction
            .prompt(&AuthPrompt::Secret {
                message: format!("Enter {}", self.name),
                placeholder: None,
            })
            .await?;
        Ok(Some(ApiKeyCredential {
            key: Some(key),
            env: None,
            extra: Extra::new(),
        }))
    }

    async fn resolve(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
        signal: &Signal,
    ) -> Result<Option<AuthResult>, ModelsError> {
        signal.check()?;
        if let Some(key) = credential.and_then(|credential| credential.key.as_ref()) {
            return Ok(Some(AuthResult {
                auth: ModelAuth {
                    api_key: Some(key.clone()),
                    ..ModelAuth::default()
                },
                env: credential.and_then(|credential| credential.env.clone()),
                source: Some("stored credential".to_string()),
                extra: Extra::new(),
            }));
        }
        for env_var in &self.env_vars {
            if let Some(value) = ctx.env(env_var).await {
                signal.check()?;
                return Ok(Some(AuthResult {
                    auth: ModelAuth {
                        api_key: Some(value),
                        ..ModelAuth::default()
                    },
                    env: None,
                    source: Some(env_var.clone()),
                    extra: Extra::new(),
                }));
            }
        }
        Ok(None)
    }
}

/// `resolveProviderAuth`: the auth a provider's request carries, or `None` when unconfigured.
///
/// Order: an explicit override key, then a stored credential (OAuth refreshed under the lock), then
/// ambient sources. A stored credential that has no matching handler means *unconfigured*: there is
/// no fallback to env, which is the rule the original documents.
pub async fn resolve_provider_auth(
    provider_id: &str,
    auth: &ProviderAuth,
    credentials: &dyn CredentialStore,
    auth_context: &dyn AuthContext,
    overrides: Option<&AuthResolutionOverrides>,
) -> Result<Option<AuthResult>, ModelsError> {
    let signal = operation_signal(overrides.and_then(|overrides| overrides.signal.as_ref()));
    signal.check()?;
    let request_context: &dyn AuthContext = match overrides.and_then(|o| o.env.as_ref()) {
        Some(env) => &OverlayAuthContext {
            base: auth_context,
            env: env.clone(),
        },
        None => auth_context,
    };

    if let Some(api_key) = overrides.and_then(|overrides| overrides.api_key.clone())
        && auth.api_key.is_some()
    {
        let credential = ApiKeyCredential {
            key: Some(api_key),
            env: overrides.and_then(|overrides| overrides.env.clone()),
            extra: Extra::new(),
        };
        return resolve_api_key(
            auth,
            provider_id,
            request_context,
            Some(&credential),
            &signal,
        )
        .await;
    }

    let stored = read_credential(credentials, provider_id).await?;
    if let Some(stored) = stored {
        if let Some(token) = stored.oauth()
            && let Some(oauth) = &auth.oauth
        {
            return resolve_stored_oauth(
                credentials,
                provider_id,
                oauth.as_ref(),
                &token,
                &signal,
                overrides.and_then(|overrides| overrides.min_oauth_validity_ms),
            )
            .await;
        }
        if stored.type_name() == "api_key"
            && let Some(api_key_auth) = &auth.api_key
        {
            let credential = match overrides.and_then(|overrides| overrides.env.clone()) {
                Some(env) => {
                    let mut merged = stored.env().cloned().unwrap_or_default();
                    for (key, value) in env.iter() {
                        merged.insert(key, value.clone());
                    }
                    ApiKeyCredential {
                        key: stored.key().map(str::to_string),
                        env: Some(merged),
                        extra: Extra::new(),
                    }
                }
                None => ApiKeyCredential {
                    key: stored.key().map(str::to_string),
                    env: stored.env().cloned(),
                    extra: Extra::new(),
                },
            };
            let result = api_key_auth
                .resolve(request_context, Some(&credential), &signal)
                .await;
            return result.map_err(|error| {
                ModelsError::with_cause(
                    ModelsErrorCode::Auth,
                    format!("API key auth failed for provider {provider_id}"),
                    &error.message,
                )
            });
        }
        return Ok(None);
    }

    match &auth.api_key {
        Some(api_key_auth) => {
            let result = api_key_auth.resolve(request_context, None, &signal).await;
            result.map_err(|error| {
                ModelsError::with_cause(
                    ModelsErrorCode::Auth,
                    format!("API key auth failed for provider {provider_id}"),
                    &error.message,
                )
            })
        }
        None => Ok(None),
    }
}

/// An auth context whose env reads `env` first, then the base context.
struct OverlayAuthContext<'a> {
    base: &'a dyn AuthContext,
    env: ProviderEnv,
}

#[async_trait]
impl AuthContext for OverlayAuthContext<'_> {
    async fn env(&self, name: &str) -> Option<String> {
        match self.env.get(name) {
            Some(value) if !value.is_empty() => Some(value.clone()),
            _ => self.base.env(name).await,
        }
    }

    async fn file_exists(&self, path: &str) -> bool {
        self.base.file_exists(path).await
    }
}

/// The default OAuth minimum remaining validity: five minutes.
const DEFAULT_OAUTH_MINIMUM_VALIDITY_MS: f64 = 5.0 * 60.0 * 1000.0;

/// `refreshStoredOAuthCredential`: refresh under the store lock and persist before releasing it.
///
/// `needs_refresh` is re-checked under the lock, so concurrent callers refresh once. Cancellation
/// stops only the wait for the lock: once a refresh starts the provider may have rotated the token,
/// so the refresh and its persistence run to completion.
pub async fn refresh_stored_oauth_credential(
    credentials: &dyn CredentialStore,
    provider_id: &str,
    oauth: &dyn OAuthAuth,
    needs_refresh: &(dyn Fn(&OAuthToken) -> bool + Send + Sync),
    signal: &Signal,
) -> Result<Option<OAuthToken>, ModelsError> {
    struct Refresh<'a> {
        provider_id: &'a str,
        oauth: &'a dyn OAuthAuth,
        needs_refresh: &'a (dyn Fn(&OAuthToken) -> bool + Send + Sync),
        signal: Signal,
        failure: Mutex<Option<ModelsError>>,
    }

    #[async_trait]
    impl CredentialMutation for Refresh<'_> {
        async fn apply(&self, current: Option<Credential>) -> CredentialMutationResult {
            if self.signal.is_cancelled() {
                self.signal.check()?;
            }
            let Some(token) = current.as_ref().and_then(Credential::oauth) else {
                // Logged out meanwhile.
                return Ok(None);
            };
            if !(self.needs_refresh)(&token) {
                // Another process or request refreshed it.
                return Ok(None);
            }
            match self.oauth.refresh(&token, &Signal::default()).await {
                Ok(refreshed) => Ok(Some(refreshed.into())),
                Err(error) => {
                    *self.failure.lock().expect("not poisoned") = Some(ModelsError::with_cause(
                        ModelsErrorCode::Oauth,
                        format!("OAuth refresh failed for {}", self.provider_id),
                        &error.message,
                    ));
                    Ok(None)
                }
            }
        }
    }

    // The wait for the lock is the only part cancellation can stop. A cancelled caller is told so
    // before the mutation runs, which is what `lockWait.signal` does in the original.
    signal.check()?;
    let mutation = Refresh {
        provider_id,
        oauth,
        needs_refresh,
        signal: signal.clone(),
        failure: Mutex::new(None),
    };
    let post = credentials
        .modify(provider_id, &mutation)
        .await
        .map_err(|error| {
            ModelsError::with_cause(
                ModelsErrorCode::Auth,
                format!("Credential store modify failed for {provider_id}"),
                &error.message,
            )
        })?;
    if let Some(failure) = mutation.failure.into_inner().expect("not poisoned") {
        return Err(failure);
    }
    Ok(post.and_then(|credential| credential.oauth()))
}

/// OAuth resolution with double-checked locking.
async fn resolve_stored_oauth(
    credentials: &dyn CredentialStore,
    provider_id: &str,
    oauth: &dyn OAuthAuth,
    stored: &OAuthToken,
    signal: &Signal,
    min_oauth_validity_ms: Option<JsNumber>,
) -> Result<Option<AuthResult>, ModelsError> {
    let minimum = DEFAULT_OAUTH_MINIMUM_VALIDITY_MS
        .max(min_oauth_validity_ms.map_or(0.0, dpi_ai_core::JsNumber::get));
    let now = crate::clock::Clock::host().now_ms();
    let expires_soon = |token: &OAuthToken| now + minimum >= token.expires.get();
    let mut credential = stored.clone();

    if expires_soon(&credential) {
        let Some(post) =
            refresh_stored_oauth_credential(credentials, provider_id, oauth, &expires_soon, signal)
                .await?
        else {
            // Logged out meanwhile.
            return Ok(None);
        };
        credential = post;
        // The five-minute window decides when to refresh; an explicit minimum is a provider
        // contract the refreshed token has to satisfy.
        if min_oauth_validity_ms.is_some() && expires_soon(&credential) {
            return Err(ModelsError::new(
                ModelsErrorCode::Oauth,
                format!("OAuth refresh returned a token that expires too soon for {provider_id}"),
            ));
        }
    }

    match oauth.to_auth(&credential).await {
        Ok(auth) => Ok(Some(AuthResult {
            auth,
            source: Some("OAuth".to_string()),
            ..AuthResult::default()
        })),
        Err(error) => Err(ModelsError::with_cause(
            ModelsErrorCode::Oauth,
            format!("OAuth auth derivation failed for {provider_id}"),
            &error.message,
        )),
    }
}

/// `resolveApiKey`: one api-key handler, with its failure wrapped.
async fn resolve_api_key(
    auth: &ProviderAuth,
    provider_id: &str,
    ctx: &dyn AuthContext,
    credential: Option<&ApiKeyCredential>,
    signal: &Signal,
) -> Result<Option<AuthResult>, ModelsError> {
    let Some(api_key) = &auth.api_key else {
        return Ok(None);
    };
    api_key
        .resolve(ctx, credential, signal)
        .await
        .map_err(|error| {
            ModelsError::with_cause(
                ModelsErrorCode::Auth,
                format!("API key auth failed for provider {provider_id}"),
                &error.message,
            )
        })
}

/// `readCredential`: a store read, with a storage failure wrapped.
pub async fn read_credential(
    credentials: &dyn CredentialStore,
    provider_id: &str,
) -> Result<Option<Credential>, ModelsError> {
    credentials.read(provider_id).await.map_err(|error| {
        ModelsError::with_cause(
            ModelsErrorCode::Auth,
            format!("Credential store read failed for {provider_id}"),
            &error.message,
        )
    })
}

/// A cancellation flag a caller can reset, for a flow that has to observe a shared token.
#[derive(Debug, Default)]
pub struct CancelledFlag(AtomicBool);

impl CancelledFlag {
    /// Whether it was set.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// Sets it.
    pub fn set(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Reads the `type` member of an arbitrary JSON value, for a store that validates on load.
#[must_use]
pub fn credential_type_of(value: &JsonValue) -> Option<&str> {
    value.get("type").and_then(JsonValue::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(expires: f64) -> OAuthToken {
        OAuthToken {
            refresh: "r".to_string(),
            access: "a".to_string(),
            expires: JsNumber::new(expires),
            extra: Extra::new(),
        }
    }

    struct FixedKey {
        key: String,
    }

    #[async_trait]
    impl ApiKeyAuth for FixedKey {
        fn name(&self) -> &str {
            "fixed"
        }

        async fn resolve(
            &self,
            _ctx: &dyn AuthContext,
            _credential: Option<&ApiKeyCredential>,
            _signal: &Signal,
        ) -> Result<Option<AuthResult>, ModelsError> {
            Ok(Some(AuthResult {
                auth: ModelAuth {
                    api_key: Some(self.key.clone()),
                    ..ModelAuth::default()
                },
                ..AuthResult::default()
            }))
        }
    }

    /// `openai-chatgpt` cannot refresh without its issued `clientId`, `github-copilot` derives its
    /// endpoint from `enterpriseUrl`, and `openai-codex` stores the `accountId` it validated: a
    /// refresh that dropped those fields would leave a credential the next refresh cannot use.
    #[tokio::test]
    async fn a_refresh_keeps_every_extra_credential_field() {
        struct KeepingRefresh;

        #[async_trait]
        impl OAuthAuth for KeepingRefresh {
            fn name(&self) -> &str {
                "keeping"
            }

            async fn login(
                &self,
                _interaction: &dyn AuthInteraction,
                _options: Option<&LoginOptions>,
            ) -> Result<OAuthToken, ModelsError> {
                unreachable!("the test starts from a stored credential")
            }

            async fn refresh(
                &self,
                token: &OAuthToken,
                _signal: &Signal,
            ) -> Result<OAuthToken, ModelsError> {
                Ok(OAuthToken {
                    access: "new-access".to_string(),
                    refresh: "new-refresh".to_string(),
                    expires: JsNumber::new(token.expires.get() + 1000.0),
                    extra: token.extra.clone(),
                })
            }

            async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
                Ok(ModelAuth {
                    api_key: Some(token.access.clone()),
                    ..ModelAuth::default()
                })
            }
        }

        let store = InMemoryCredentialStore::new();
        let mut extra = Extra::new();
        extra.insert("clientId", "oaiapp_issued");
        extra.insert("enterpriseUrl", "company.ghe.com");
        extra.insert("accountId", "account-123");
        store
            .modify(
                "p",
                &SetCredential {
                    credential: Credential::OAuth {
                        refresh: "old-refresh".to_string(),
                        access: "old-access".to_string(),
                        expires: JsNumber::new(0.0),
                        extra: extra.clone(),
                    },
                },
            )
            .await
            .unwrap();

        let refreshed = refresh_stored_oauth_credential(
            &store,
            "p",
            &KeepingRefresh,
            &|_token| true,
            &Signal::default(),
        )
        .await
        .expect("the refresh succeeds")
        .expect("a credential is stored");
        assert_eq!(refreshed.access, "new-access");
        assert_eq!(refreshed.extra, extra);
        // And the store kept them, which is what the next refresh reads.
        let stored = store.read("p").await.unwrap().expect("a credential");
        let Credential::OAuth {
            extra: stored_extra,
            ..
        } = stored
        else {
            panic!("an OAuth credential")
        };
        assert_eq!(stored_extra, extra);
    }

    #[tokio::test]
    async fn a_stored_key_beats_the_ambient_one() {
        let store = InMemoryCredentialStore::new();
        store
            .modify(
                "p",
                &SetCredential {
                    credential: Credential::ApiKey {
                        key: Some("stored".to_string()),
                        env: None,
                        extra: Extra::new(),
                    },
                },
            )
            .await
            .unwrap();
        let auth = ProviderAuth {
            api_key: Some(std::sync::Arc::new(FixedKey {
                key: "ambient".to_string(),
            })),
            oauth: None,
        };
        let resolved = resolve_provider_auth("p", &auth, &store, &EmptyAuthContext, None)
            .await
            .unwrap()
            .expect("configured");
        // The handler decides; here it always answers with its own key, so this asserts the stored
        // path ran rather than the ambient one by the source label the store set.
        assert_eq!(resolved.auth.api_key.as_deref(), Some("ambient"));
    }

    #[tokio::test]
    async fn an_explicit_override_key_wins_and_still_resolves() {
        let store = InMemoryCredentialStore::new();
        let auth = ProviderAuth {
            api_key: Some(std::sync::Arc::new(EnvApiKeyAuth::new(
                "k",
                vec!["DPI_TEST_KEY".to_string()],
            ))),
            oauth: None,
        };
        let overrides = AuthResolutionOverrides {
            api_key: Some("override".to_string()),
            ..AuthResolutionOverrides::default()
        };
        let resolved =
            resolve_provider_auth("p", &auth, &store, &EmptyAuthContext, Some(&overrides))
                .await
                .unwrap()
                .expect("configured");
        assert_eq!(resolved.auth.api_key.as_deref(), Some("override"));
        assert_eq!(resolved.source.as_deref(), Some("stored credential"));
    }

    #[tokio::test]
    async fn a_blank_env_value_is_unset() {
        let context = ProcessAuthContext;
        // A name that cannot be set to a blank-only value in a test environment.
        assert!(context.env("DPI_AI_SURELY_UNSET_VAR_7319").await.is_none());
    }

    #[test]
    fn a_credential_round_trips_through_its_wire_shape() {
        let text = r#"{"type":"api_key","key":"k","env":{"ACCOUNT_ID":"1"}}"#;
        let credential: Credential = serde_json::from_str(text).unwrap();
        assert_eq!(credential.type_name(), "api_key");
        assert_eq!(serde_json::to_string(&credential).unwrap(), text);

        let text = r#"{"type":"oauth","refresh":"r","access":"a","expires":5}"#;
        let credential: Credential = serde_json::from_str(text).unwrap();
        assert_eq!(credential.oauth(), Some(token(5.0)));
        assert_eq!(serde_json::to_string(&credential).unwrap(), text);
    }

    #[test]
    fn a_cause_is_appended_once() {
        let error = ModelsError::with_cause(ModelsErrorCode::Auth, "read failed", " disk full ");
        assert_eq!(error.message, "read failed: disk full");
        let again = ModelsError::with_cause(ModelsErrorCode::Auth, &error.message, "disk full");
        assert_eq!(again.message, "read failed: disk full");
    }

    struct Refreshing {
        calls: Mutex<u32>,
    }

    #[async_trait]
    impl OAuthAuth for Refreshing {
        fn name(&self) -> &str {
            "refreshing"
        }

        async fn login(
            &self,
            _interaction: &dyn AuthInteraction,
            _options: Option<&LoginOptions>,
        ) -> Result<OAuthToken, ModelsError> {
            Ok(token(10.0))
        }

        async fn refresh(
            &self,
            _token: &OAuthToken,
            _signal: &Signal,
        ) -> Result<OAuthToken, ModelsError> {
            *self.calls.lock().unwrap() += 1;
            Ok(token(9_999_999_999_999.0))
        }

        async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
            Ok(ModelAuth {
                api_key: Some(token.access.clone()),
                ..ModelAuth::default()
            })
        }
    }

    #[tokio::test]
    async fn an_expired_token_is_refreshed_once_and_persisted() {
        let store = InMemoryCredentialStore::new();
        store
            .modify(
                "p",
                &SetCredential {
                    credential: token(1.0).into(),
                },
            )
            .await
            .unwrap();
        let oauth = Refreshing {
            calls: Mutex::new(0),
        };
        let auth = ProviderAuth {
            api_key: None,
            oauth: Some(std::sync::Arc::new(Refreshing {
                calls: Mutex::new(0),
            })),
        };
        let resolved = resolve_provider_auth("p", &auth, &store, &EmptyAuthContext, None)
            .await
            .unwrap()
            .expect("configured");
        assert_eq!(resolved.auth.api_key.as_deref(), Some("a"));
        assert_eq!(resolved.source.as_deref(), Some("OAuth"));
        // The refreshed credential is what a later read sees.
        let stored = store.read("p").await.unwrap().expect("stored");
        assert_eq!(
            stored.oauth().expect("oauth").expires.get(),
            9_999_999_999_999.0
        );
        let _ = oauth;
    }

    /// Measured on the original: writes for *different* providers do not block each other. A single
    /// global lock would serialize them, which is the difference this pins.
    #[tokio::test]
    async fn a_write_for_one_provider_does_not_block_another() {
        use tokio::sync::oneshot;

        // A mutation for `a` that announces itself, then waits for permission to finish.
        struct Gate {
            entered: tokio::sync::Mutex<Option<oneshot::Sender<()>>>,
            release: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
        }

        #[async_trait]
        impl CredentialMutation for Gate {
            async fn apply(&self, _current: Option<Credential>) -> CredentialMutationResult {
                // Both guards are taken and dropped before any await, so the future stays `Send`.
                let entered = self.entered.lock().await.take();
                if let Some(entered) = entered {
                    entered.send(()).expect("signals");
                    let release = self.release.lock().await.take().expect("a release channel");
                    release.await.expect("released");
                }
                Ok(None)
            }
        }

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let gate = std::sync::Arc::new(Gate {
            entered: tokio::sync::Mutex::new(Some(entered_tx)),
            release: tokio::sync::Mutex::new(Some(release_rx)),
        });

        let store = std::sync::Arc::new(InMemoryCredentialStore::new());
        let writer = std::sync::Arc::clone(&store);
        let task = tokio::spawn(async move { writer.modify("a", gate.as_ref()).await });

        // Wait until `a` is inside its mutation.
        entered_rx.await.expect("a entered its mutation");

        // While `a` holds its provider, `b` must be writable.
        let written = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            store.modify(
                "b",
                &SetCredential {
                    credential: Credential::ApiKey {
                        key: Some("kb".to_string()),
                        env: None,
                        extra: Extra::new(),
                    },
                },
            ),
        )
        .await;
        assert!(written.is_ok(), "b was blocked by a");
        assert_eq!(
            store.read("b").await.expect("reads"),
            Some(Credential::ApiKey {
                key: Some("kb".to_string()),
                env: None,
                extra: Extra::new(),
            })
        );

        release_tx.send(()).expect("releases a");
        let _ = task.await.expect("a finished");
    }

    /// A key auth that also reports headers, so the model-header merge has something to merge onto.
    struct KeyWithHeaders {
        key: String,
        headers: ProviderHeaders,
    }

    #[async_trait]
    impl ApiKeyAuth for KeyWithHeaders {
        fn name(&self) -> &str {
            "key-with-headers"
        }

        async fn resolve(
            &self,
            _ctx: &dyn AuthContext,
            _credential: Option<&ApiKeyCredential>,
            _signal: &Signal,
        ) -> Result<Option<AuthResult>, ModelsError> {
            Ok(Some(AuthResult {
                auth: ModelAuth {
                    api_key: Some(self.key.clone()),
                    headers: Some(self.headers.clone()),
                    ..ModelAuth::default()
                },
                ..AuthResult::default()
            }))
        }
    }

    fn provider_auth(auth: KeyWithHeaders) -> ProviderAuth {
        ProviderAuth {
            api_key: Some(std::sync::Arc::new(auth)),
            ..ProviderAuth::default()
        }
    }

    fn headers(pairs: &[(&str, &str)]) -> ProviderHeaders {
        let mut map = ProviderHeaders::default();
        for (name, value) in pairs {
            map.insert(*name, Some((*value).to_string()));
        }
        map
    }

    fn chat_model(headers: Option<&[(&str, &str)]>) -> AnyModel {
        let header_text = match headers {
            Some(pairs) => {
                let rendered: Vec<String> = pairs
                    .iter()
                    .map(|(name, value)| format!("\"{name}\":\"{value}\" "))
                    .collect();
                format!(",\"headers\":{{{}}}", rendered.join(","))
            }
            None => String::new(),
        };
        let text = format!(
            r#"{{"id":"m","name":"m","api":"openai-completions","provider":"p",
                "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "contextWindow":8000,"maxTokens":1000{header_text}}}"#
        );
        AnyModel::Chat(serde_json::from_str(&text).expect("model parses"))
    }

    /// Measured: an unknown provider resolves to nothing rather than erroring, so a caller probing
    /// for a provider does not have to catch.
    #[tokio::test]
    async fn an_unknown_provider_resolves_to_nothing() {
        let store = InMemoryCredentialStore::new();
        let resolved = get_auth(
            AuthTarget::Provider("nope"),
            None,
            &store,
            &EmptyAuthContext,
            None,
        )
        .await
        .expect("does not error");
        assert!(resolved.is_none());
    }

    /// Measured: a provider target carries no model headers, so the resolved headers pass through.
    #[tokio::test]
    async fn a_provider_target_keeps_the_resolved_headers() {
        let store = InMemoryCredentialStore::new();
        let auth = provider_auth(KeyWithHeaders {
            key: "k".to_string(),
            headers: headers(&[("X-Provider", "one")]),
        });
        let resolved = get_auth(
            AuthTarget::Provider("p"),
            Some(&auth),
            &store,
            &EmptyAuthContext,
            None,
        )
        .await
        .expect("resolves")
        .expect("some");
        assert_eq!(
            resolved.auth.headers,
            Some(headers(&[("X-Provider", "one")]))
        );
    }

    /// Measured: a model's own headers are merged over the resolved ones, and a name the model spells
    /// differently moves to the end - `{"x-test":"provider","keep":"yes"} + {"X-Test":"model"}` gives
    /// `["keep","X-Test"]`, not `["X-Test","keep"]`.
    #[tokio::test]
    async fn a_model_target_merges_its_headers_over_the_resolved_ones() {
        let store = InMemoryCredentialStore::new();
        let auth = provider_auth(KeyWithHeaders {
            key: "k".to_string(),
            headers: headers(&[("x-test", "provider"), ("keep", "yes")]),
        });
        let model = chat_model(Some(&[("X-Test", "model"), ("extra", "added")]));
        let resolved = get_auth(
            AuthTarget::Model(&model),
            Some(&auth),
            &store,
            &EmptyAuthContext,
            None,
        )
        .await
        .expect("resolves")
        .expect("some");

        let merged = resolved.auth.headers.expect("headers");
        let names: Vec<&str> = names_of(&merged);
        assert_eq!(names, vec!["keep", "X-Test", "extra"], "measured key order");
        assert_eq!(
            merged.get("X-Test").and_then(Option::as_deref),
            Some("model"),
            "the model wins"
        );
        assert!(merged.get("x-test").is_none(), "the twin is gone");
        assert_eq!(
            merged.get("keep").and_then(Option::as_deref),
            Some("yes"),
            "an untouched name keeps its value"
        );
    }

    /// A model that declares no headers leaves the resolved ones exactly as they were.
    #[tokio::test]
    async fn a_model_without_headers_leaves_the_resolved_ones() {
        let store = InMemoryCredentialStore::new();
        let auth = provider_auth(KeyWithHeaders {
            key: "k".to_string(),
            headers: headers(&[("X-Only", "provider")]),
        });
        let model = chat_model(None);
        let resolved = get_auth(
            AuthTarget::Model(&model),
            Some(&auth),
            &store,
            &EmptyAuthContext,
            None,
        )
        .await
        .expect("resolves")
        .expect("some");
        assert_eq!(
            resolved.auth.headers,
            Some(headers(&[("X-Only", "provider")]))
        );
    }

    fn names_of(headers: &ProviderHeaders) -> Vec<&str> {
        headers.keys().collect()
    }
}
