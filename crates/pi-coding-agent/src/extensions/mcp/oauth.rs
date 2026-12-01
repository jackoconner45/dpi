// pi's OAuth credential store and its side of an MCP server sign-in, from `extensions/mcp/oauth.ts`.
//
// Connections never start a browser flow on their own. They send the stored access token and, after a
// 401, try the stored refresh token. When that is not possible they fail with an authorization error,
// and the user signs in through `/mcp` or `pi mcp login`.
//
// Credentials live in `<agent-dir>/mcp-auth.json`, keyed by server name and URL, and are read and
// written through the same locked file store `auth.json` uses.
//
// ## What is here
//
// The credential store, pi's identity for sign-in and refresh, and the page a finished sign-in
// shows. Everything protocol-level is pi-mcp's: the two halves of the sign-in (`oauth::sign_in`), the
// loopback callback server (`oauth::callback`, `oauth::loopback`), the token provider and its refresh
// policy (`oauth::auth_provider`), and the settings type (`oauth::client_settings`). This module
// supplies the parts that are pi's rather than the protocol's: where credentials live, the client
// name and documents a registration presents, and the HTML page.
//
// ## The refresh lock is in-process
//
// The original serialises refreshes of one server across processes with `proper-lockfile`. This port
// serialises them within the process (one `tokio::sync::Mutex` per store key): a second process
// refreshing the same server holds its own lock. The original's own comment says a lost lock at worst
// lets two refreshes overlap, and the token check under the lock is what keeps the outcome correct
// there; here a cross-process race would rotate the refresh token twice and lose the grant. A
// file lock is a later change to this module, not to its callers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_ai_core::{JsonObject, JsonValue};
use pi_mcp::McpError;
use pi_mcp::oauth::callback::OAuthCallbackPage;
// The store traits are part of this module's re-export surface: `cli.rs` implements
// `McpOAuthServerStore` through this path, so the supertrait has to be nameable here too.
pub use pi_mcp::oauth::client_settings::{McpOAuthServerStore, McpOAuthStateStore};
pub use pi_mcp::oauth::client_settings::{
    ClientRegistration, McpClientMetadataDocuments,
};
use pi_mcp::oauth::flow::OAuthState;
use pi_mcp::oauth::types::{OAuthTokens, parse_client_information, parse_oauth_tokens};
use serde_json::Value;

use crate::config::DEFAULT_APP_NAME;
use crate::core::auth_storage::{AuthStorageBackend, FileAuthStorageBackend, LockResult};
use crate::mcp_servers::McpServerConfig;
use crate::resolve_config_value::resolve_config_value_or_throw;

// pi-mcp's OAuth client, re-exported so this extension's callers keep naming one module. The sign-in
// driver is `cli::sign_in_mcp_server`; these are the pieces it and the connections share.
pub use pi_mcp::oauth::auth_provider::{
    McpAuthProvider, McpAuthProviderOptions, create_mcp_auth_provider, refresh_stored_tokens,
};
pub use pi_mcp::oauth::client_settings::{McpOAuthSettings, RefreshWork};

/// A refresh lock that its holder stopped renewing (the process was killed) is taken over after this.
pub const REFRESH_LOCK_STALE_MS: u64 = 20_000;
/// How long to wait for another process's refresh: longer than a stale lock lives.
pub const REFRESH_LOCK_WAIT_MS: u64 = 25_000;
/// The retry interval of the refresh lock.
pub const REFRESH_LOCK_RETRY_MS: u64 = 100;

/// Access tokens this close to expiry are refreshed before they are sent.
const REFRESH_SKEW_MS: f64 = 30_000.0;

/// pi's identity for sign-in and refresh, `PI_CLIENT`.
pub const PI_CLIENT_METADATA_BASE_URL: &str = "https://pi.dev/oauth";

/// The OAuth settings of a server entry, `oauthSettings()` plus `piSettings`.
///
/// The `oauth` object is parsed, its secret resolved (so a missing variable fails here rather than at
/// the first request), and `auto` registration becomes `dcr` in a build whose name is not pi: a
/// rebranded build would otherwise present pi's Client ID Metadata Documents under its own name.
///
/// # Errors
///
/// Returns the reason the secret could not be resolved.
pub fn oauth_settings_from_config(
    server: &str,
    config: &McpServerConfig,
) -> Result<McpOAuthSettings, String> {
    let Some(oauth) = config
        .as_object()
        .get("oauth")
        .and_then(JsonValue::as_object)
    else {
        return Ok(McpOAuthSettings::default());
    };
    let client_secret = match oauth.get("clientSecret").and_then(JsonValue::as_str) {
        Some(secret) => Some(
            resolve_config_value_or_throw(
                secret,
                &format!("MCP server \"{server}\" oauth.clientSecret"),
                None,
            )
            .map_err(|error| error.message())?,
        ),
        None => None,
    };
    let settings = McpOAuthSettings {
        client_id: oauth
            .get("clientId")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        client_secret,
        callback_port: oauth
            .get("callbackPort")
            .and_then(JsonValue::as_number)
            .map(|port| port.get() as u16),
        callback_url: oauth
            .get("callbackUrl")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        scope: oauth
            .get("scope")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        client_name: oauth
            .get("clientName")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        client_registration: oauth
            .get("clientRegistration")
            .and_then(JsonValue::as_str)
            .map(ClientRegistration::parse)
            .unwrap_or_default(),
        auth_server_metadata_url: oauth
            .get("authServerMetadataUrl")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
    };
    Ok(pi_settings(settings))
}

/// `piSettings`: a rebranded build registers its own client instead of claiming pi's documents.
#[must_use]
pub fn pi_settings(settings: McpOAuthSettings) -> McpOAuthSettings {
    if settings.client_registration == ClientRegistration::Auto && DEFAULT_APP_NAME != "pi" {
        McpOAuthSettings {
            client_registration: ClientRegistration::Dcr,
            ..settings
        }
    } else {
        settings
    }
}

/// pi's Client ID Metadata Documents on pi.dev: `client.json` and `<callback ID>/client.json`.
#[must_use]
pub fn pi_client_metadata_documents() -> McpClientMetadataDocuments {
    McpClientMetadataDocuments::new(PI_CLIENT_METADATA_BASE_URL, |url| {
        crate::mcp_servers::is_client_metadata_document_callback(Some(url))
    })
}

/// Per-server OAuth state (client registration, tokens, pending PKCE verifier) in `mcp-auth.json`.
pub struct McpOAuthCredentialStore {
    backend: Arc<AuthStorageBackend>,
    /// Directory for the refresh lock state. `None` serialises refreshes in this process only.
    lock_dir: Option<PathBuf>,
    /// The in-process refresh locks, one per store key.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl McpOAuthCredentialStore {
    /// The store of `<agent_dir>/mcp-auth.json`.
    #[must_use]
    pub fn new(agent_dir: &Path) -> Self {
        let path = agent_dir.join("mcp-auth.json");
        Self::from_backend(
            AuthStorageBackend::File(FileAuthStorageBackend::new(path.to_string_lossy())),
            Some(agent_dir.to_path_buf()),
        )
    }

    /// A store over `backend`, serialising refreshes in this process when `lock_dir` is given.
    #[must_use]
    pub fn from_backend(backend: AuthStorageBackend, lock_dir: Option<PathBuf>) -> Self {
        Self {
            backend: Arc::new(backend),
            lock_dir,
            locks: Mutex::new(HashMap::new()),
        }
    }

    /// The store handle of one server, keyed by name and URL.
    #[must_use]
    pub fn for_server(&self, name: &str, server_url: &str) -> Arc<dyn McpOAuthServerStore> {
        let (key, legacy_key) = store_keys(name, server_url);
        Arc::new(ServerStore {
            backend: Arc::clone(&self.backend),
            lock: self.refresh_lock(&key),
            key,
            legacy_key,
        })
    }

    /// The stored tokens of a server, for noticing sign-ins done by another process. Does not take
    /// over legacy state.
    #[must_use]
    pub fn tokens(&self, name: &str, server_url: &str) -> Option<OAuthTokens> {
        let (key, legacy_key) = store_keys(name, server_url);
        let states = self
            .backend
            .with_lock(&mut |current| LockResult::unchanged(parse_states(current)))
            .ok()?;
        let entry = states.get(&key).or_else(|| states.get(&legacy_key))?;
        state_from_json(entry).tokens
    }

    /// Removes a server's credentials, answering whether there were any. Takes over legacy state.
    pub fn remove(&self, name: &str, server_url: &str) -> bool {
        let (key, legacy_key) = store_keys(name, server_url);
        let result = self.backend.with_lock(&mut |current| {
            let mut states = parse_states(current);
            let stored = if states.contains_key(&key) {
                key.clone()
            } else if states.contains_key(&legacy_key) {
                legacy_key.clone()
            } else {
                return LockResult::unchanged(false);
            };
            states.remove(&stored);
            LockResult {
                result: true,
                next: Some(serialize_states(&states)),
            }
        });
        result.unwrap_or(false)
    }

    /// The lock of one store key, created on first use.
    fn refresh_lock(&self, key: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        self.lock_dir.as_ref()?;
        let mut locks = self.locks.lock().expect("locks");
        Some(Arc::clone(
            locks
                .entry(key.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        ))
    }
}

/// One server's handle on the credential store.
struct ServerStore {
    backend: Arc<AuthStorageBackend>,
    /// The in-process refresh lock, absent when refreshes are not serialised.
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
    key: String,
    legacy_key: String,
}

impl ServerStore {
    /// Reads the states file, letting `change` edit it and writing it back when it says so.
    fn edit(
        &self,
        change: impl FnOnce(&mut HashMap<String, JsonValue>) -> Option<JsonValue>,
    ) -> Result<Option<JsonValue>, McpError> {
        let mut change = Some(change);
        self.backend
            .with_lock(&mut |current| {
                let mut states = parse_states(current);
                let change = change.take().expect("with_lock calls the operation once");
                let result = change(&mut states);
                match result {
                    Some(_) => LockResult {
                        result,
                        next: Some(serialize_states(&states)),
                    },
                    None => LockResult::unchanged(None),
                }
            })
            .map_err(storage_error)
    }
}

#[async_trait]
impl McpOAuthStateStore for ServerStore {
    async fn load(&self) -> Result<Option<OAuthState>, McpError> {
        let states = self
            .backend
            .with_lock(&mut |current| {
                let mut states = parse_states(current);
                // The first server to load legacy state takes it over; others with the same URL sign
                // in again.
                if states.contains_key(&self.key) || !states.contains_key(&self.legacy_key) {
                    return LockResult::unchanged(states);
                }
                let legacy = states.remove(&self.legacy_key).expect("checked");
                states.insert(self.key.clone(), legacy);
                let next = serialize_states(&states);
                LockResult {
                    result: states,
                    next: Some(next),
                }
            })
            .map_err(storage_error)?;
        Ok(states.get(&self.key).map(state_from_json))
    }

    async fn save(&self, state: OAuthState) -> Result<(), McpError> {
        let value = state_to_json(&state);
        self.edit(|states| {
            states.insert(self.key.clone(), value.clone());
            Some(value)
        })?;
        Ok(())
    }

}

#[async_trait]
impl McpOAuthServerStore for ServerStore {
    async fn with_refresh_lock(
        &self,
        work: Box<dyn FnOnce() -> RefreshWork + Send>,
    ) -> Result<(), McpError> {
        match &self.lock {
            Some(lock) => {
                let _guard = lock.lock().await;
                work().await
            }
            None => work().await,
        }
    }
}

/// The environment variable name a config value reference names, `getConfigValueEnvVarName`.
fn storage_error(error: pi_ai::auth::ModelsError) -> McpError {
    McpError::Io(error.message)
}

/// Keys of a server's state: by name and URL, so servers sharing a URL keep separate accounts, and the
/// legacy key by URL alone, written by older versions.
#[must_use]
pub fn store_keys(name: &str, server_url: &str) -> (String, String) {
    let legacy_key = server_url.to_owned();
    (
        format!("{}|{legacy_key}", pi_mcp::mcp_namespace(name)),
        legacy_key,
    )
}

/// The states file as a JSON object of server keys to stored states.
fn parse_states(content: Option<&str>) -> HashMap<String, JsonValue> {
    let Some(content) = content.filter(|text| !text.trim().is_empty()) else {
        return HashMap::new();
    };
    match JsonValue::parse(content) {
        Ok(JsonValue::Object(object)) => object
            .iter()
            .map(|(key, value)| (key.to_owned(), value.clone()))
            .collect(),
        _ => HashMap::new(),
    }
}

/// The states file text, `JSON.stringify(states, null, 2)` plus a newline.
fn serialize_states(states: &HashMap<String, JsonValue>) -> String {
    let mut object = JsonObject::new();
    // The file's keys are written in name order, as a JavaScript object's string keys are.
    let mut keys: Vec<&String> = states.keys().collect();
    keys.sort();
    for key in keys {
        object.insert(key.as_str(), states[key].clone());
    }
    let text = serde_json::to_string_pretty(&Value::from(JsonValue::Object(object)))
        .expect("a JSON object serializes");
    format!("{text}\n")
}

/// A stored state as the entry the file holds.
fn state_to_json(state: &OAuthState) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("serverUrl", state.server_url.as_str());
    if let Some(client) = &state.client_information {
        object.insert("clientInformation", client.to_value());
    }
    if let Some(tokens) = &state.tokens {
        object.insert("tokens", tokens_to_json(tokens));
    }
    if let Some(expires_at) = state.tokens_expire_at {
        object.insert("tokensExpireAt", expires_at);
    }
    if let Some(verifier) = &state.code_verifier {
        object.insert("codeVerifier", verifier.as_str());
    }
    if let Some(oauth_state) = &state.oauth_state {
        object.insert("oauthState", oauth_state.as_str());
    }
    // `discovery` is not persisted: the cached discovery is an optimisation, and a refresh without it
    // discovers again, which is the original's own path when the cache is empty.
    JsonValue::Object(object)
}

/// A file entry as a stored state, ignoring what this port does not persist.
fn state_from_json(value: &JsonValue) -> OAuthState {
    let object = value.as_object();
    let string = |key: &str| {
        object
            .and_then(|object| object.get(key))
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
    };
    OAuthState {
        server_url: string("serverUrl").unwrap_or_default(),
        client_information: object
            .and_then(|object| object.get("clientInformation"))
            .and_then(|value| parse_client_information(&Value::from(value.clone())).ok()),
        tokens: object
            .and_then(|object| object.get("tokens"))
            .and_then(|value| parse_oauth_tokens(&Value::from(value.clone())).ok()),
        tokens_expire_at: object
            .and_then(|object| object.get("tokensExpireAt"))
            .and_then(JsonValue::as_number)
            .map(|number| number.get()),
        code_verifier: string("codeVerifier"),
        oauth_state: string("oauthState"),
        discovery: None,
    }
}

/// The tokens as the entry holds them, in the token endpoint's field names.
fn tokens_to_json(tokens: &OAuthTokens) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("access_token", tokens.access_token.as_str());
    object.insert("token_type", tokens.token_type.as_str());
    if let Some(expires_in) = tokens.expires_in {
        object.insert("expires_in", expires_in);
    }
    if let Some(scope) = &tokens.scope {
        object.insert("scope", scope.as_str());
    }
    if let Some(refresh_token) = &tokens.refresh_token {
        object.insert("refresh_token", refresh_token.as_str());
    }
    if let Some(id_token) = &tokens.id_token {
        object.insert("id_token", id_token.as_str());
    }
    for (key, value) in &tokens.extra {
        object.insert(key.as_str(), value.clone());
    }
    JsonValue::Object(object)
}

/// The page a finished sign-in shows in the browser, `renderCallbackPage`.
///
/// The page itself is pi-ai's (`utils/oauth-page.ts`); the success sentence is MCP's own, because the
/// user signed in to an MCP server rather than to a model provider.
#[must_use]
pub fn render_callback_page(page: &OAuthCallbackPage) -> String {
    match page {
        OAuthCallbackPage::Ok => {
            pi_ai::oauth::oauth_page::oauth_success_html("Signed in to the MCP server. You may now close this page.")
        }
        OAuthCallbackPage::Error { message, details } => {
            pi_ai::oauth::oauth_page::oauth_error_html(message, details.as_deref())
        }
    }
}
