// The ambient inputs the OAuth flows read: `fetch`, `Date.now()`, `setTimeout`, `crypto.*` and
// `getProviderEnvValue` (`packages/ai/src/auth/oauth/*.ts` and `packages/ai/src/utils/provider-env.ts`).
//
// The original reads all five from the global scope, which is what makes its own tests able to
// replace them (`vi.stubGlobal("fetch", ...)`, fake timers, patched `crypto`). Rust has no global
// scope to swap, so they are one injected value: every flow takes an [`OAuthContext`] and reads
// nothing else. The gates that make the port's oracles possible all sit here.
//
// ## Why cancellation is a field of the context
//
// The original's flows take a `ProviderAuthInteraction`, which is an `AuthInteraction` plus
// `signal: AbortSignal`, and every flow checks it: a cancelled login rejects with `Login cancelled`,
// the device-code sleep is abortable, and an in-flight request carries the signal. The crate's
// [`crate::auth::AuthInteraction`] has no signal and `OAuthAuth::login` takes none, so the token lives
// here instead: the app builds the context for one login and cancels its token.
//
// `refresh` is different: it already takes the crate's [`crate::auth::Signal`], which is checked where
// the original calls `signal.throwIfAborted()`. A `Signal` cannot hand out the [`CancelToken`] an
// [`HttpRequest`] needs, so an in-flight refresh is not interrupted; that matches the one call site
// that matters, where [`crate::auth::refresh_stored_oauth_credential`] refreshes under the store lock
// with an empty signal.
//
// ## Deviations stated here
//
//   * **The clock and the timers are values.** `Date.now()` is [`Clock::now`]; `setTimeout` is a
//     [`Sleeper`], so a poll sequence is recorded without waiting.
//   * **The environment is injected.** `getProviderEnvValue` reads `process.env` (and Bun's
//     `/proc/self/environ` fallback); [`OAuthEnv`] is the boundary, and unlike `auth::AuthContext`
//     the process reader is not the default, because reading the environment is a host decision.
//   * **Randomness is injected.** `crypto.getRandomValues`, `crypto.randomUUID` and `randomBytes` are
//     one [`OAuthRandom`], so a PKCE verifier or a callback path is reproducible.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dpi_ai_core::json::{JsonValue, OrderedMap};
use dpi_ai_core::{CancelToken, JsNumber};
use rand::RngExt;

use crate::auth::{ModelsError, ModelsErrorCode, Signal};
use crate::clock::Clock;
use crate::http::{HttpClient, HttpError, HttpRequest};
use crate::retry::{Sleeper, TokioSleeper};

/// The rejection a cancelled login produces, in every flow that has one.
pub const LOGIN_CANCELLED: &str = "Login cancelled";

/// `crypto.getRandomValues`, `crypto.randomUUID` and `randomBytes`, as one source.
pub trait OAuthRandom: Send + Sync {
    /// `len` random bytes.
    fn bytes(&self, len: usize) -> Vec<u8>;

    /// A random (version 4, variant 1) UUID in its canonical lower-case form.
    fn uuid_v4(&self) -> String;
}

/// The OS entropy source, which is what the original draws from.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsRandom;

impl OAuthRandom for OsRandom {
    fn bytes(&self, len: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; len];
        rand::rng().fill(&mut bytes[..]);
        bytes
    }

    fn uuid_v4(&self) -> String {
        let bytes = self.bytes(16);
        // RFC 4122: version 4 in the high nibble of byte 6, variant 1 in the top two bits of byte 8.
        let mut fields = [0u8; 16];
        fields.copy_from_slice(&bytes[..16]);
        fields[6] = (fields[6] & 0x0f) | 0x40;
        fields[8] = (fields[8] & 0x3f) | 0x80;
        let hex: String = fields.iter().map(|byte| format!("{byte:02x}")).collect();
        format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    }
}

/// A scripted randomness source: prepared byte fills and UUIDs, handed out in order.
///
/// A `bytes` call with nothing left returns zeros, so a flow that draws more than the script covers
/// still completes; the flows that must be pinned draw exactly what a test scripts.
#[derive(Debug, Default)]
pub struct ScriptedRandom {
    fills: Mutex<VecDeque<Vec<u8>>>,
    uuids: Mutex<VecDeque<String>>,
}

impl ScriptedRandom {
    /// A source with the fills and UUIDs to hand out.
    #[must_use]
    pub fn new(fills: Vec<Vec<u8>>, uuids: Vec<String>) -> Self {
        Self {
            fills: Mutex::new(fills.into()),
            uuids: Mutex::new(uuids.into()),
        }
    }
}

impl OAuthRandom for ScriptedRandom {
    fn bytes(&self, len: usize) -> Vec<u8> {
        let next = self.fills.lock().expect("not poisoned").pop_front();
        match next {
            Some(fill) => fill,
            None => vec![0u8; len],
        }
    }

    fn uuid_v4(&self) -> String {
        self.uuids
            .lock()
            .expect("not poisoned")
            .pop_front()
            .unwrap_or_default()
    }
}

/// `getProviderEnvValue`: the provider-scoped environment the flows read.
pub trait OAuthEnv: Send + Sync {
    /// The value of `name`, or `None` when unset.
    fn get(&self, name: &str) -> Option<String>;
}

/// An environment with nothing set.
#[derive(Clone, Copy, Debug, Default)]
pub struct EmptyOAuthEnv;

impl OAuthEnv for EmptyOAuthEnv {
    fn get(&self, _name: &str) -> Option<String> {
        None
    }
}

/// The process environment, for the app that wants the original's ambient behaviour.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessOAuthEnv;

impl OAuthEnv for ProcessOAuthEnv {
    fn get(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

/// A fixed environment, for a test.
#[derive(Clone, Debug, Default)]
pub struct FixedOAuthEnv {
    values: OrderedMap<String>,
}

impl FixedOAuthEnv {
    /// An environment with `values` set.
    #[must_use]
    pub fn new(values: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>) -> Self {
        let mut fixed = Self::default();
        for (name, value) in values {
            fixed.values.insert(name, value.into());
        }
        fixed
    }
}

impl OAuthEnv for FixedOAuthEnv {
    fn get(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }
}

/// Every ambient input one flow reads, in one value.
///
/// Cloned per request and per spawned callback connection, so every member is shared rather than
/// copied: the context is cheap to pass by value.
#[derive(Clone)]
pub struct OAuthContext {
    /// `fetch`.
    pub http: Arc<dyn HttpClient>,
    /// `Date.now()`.
    pub clock: Clock,
    /// `setTimeout`.
    pub sleeper: Arc<dyn Sleeper>,
    /// `crypto.*`.
    pub random: Arc<dyn OAuthRandom>,
    /// `getProviderEnvValue`.
    pub env: Arc<dyn OAuthEnv>,
    /// The login's `AbortSignal`, when the host supplies one.
    pub cancel: Option<CancelToken>,
}

impl OAuthContext {
    /// A context over `http` with the host's clock, a real sleeper, OS entropy and no environment.
    ///
    /// The environment is empty rather than the process's: reading `process.env` is the host's
    /// decision (the coding agent wires [`ProcessOAuthEnv`]), which is the same rule
    /// [`crate::auth::AuthContext`] follows.
    #[must_use]
    pub fn new(http: Arc<dyn HttpClient>) -> Self {
        Self {
            http,
            clock: Clock::host(),
            sleeper: Arc::new(TokioSleeper),
            random: Arc::new(OsRandom),
            env: Arc::new(EmptyOAuthEnv),
            cancel: None,
        }
    }

    /// The same context with `clock`.
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The same context with `sleeper`.
    #[must_use]
    pub fn with_sleeper(mut self, sleeper: Arc<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    /// The same context with `random`.
    #[must_use]
    pub fn with_random(mut self, random: Arc<dyn OAuthRandom>) -> Self {
        self.random = random;
        self
    }

    /// The same context reading `env`.
    #[must_use]
    pub fn with_env(mut self, env: Arc<dyn OAuthEnv>) -> Self {
        self.env = env;
        self
    }

    /// The same context cancelled by `cancel`, the login's `AbortSignal`.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// `interaction.signal`, as the crate's [`Signal`].
    #[must_use]
    pub fn signal(&self) -> Signal {
        Signal::new(self.cancel.as_ref())
    }

    /// `getProviderEnvValue(name)`.
    #[must_use]
    pub fn env_value(&self, name: &str) -> Option<String> {
        self.env.get(name).filter(|value| !value.is_empty())
    }

    /// `signal.throwIfAborted()`, with the message the login UI matches on.
    ///
    /// # Errors
    ///
    /// Returns `Login cancelled` once the context's token is cancelled.
    pub fn check_cancelled(&self) -> Result<(), ModelsError> {
        if self.signal().is_cancelled() {
            return Err(oauth_error(LOGIN_CANCELLED));
        }
        Ok(())
    }

    /// Whether the context's token is cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.signal().is_cancelled()
    }
}

/// A flow failure: the original throws `Error(message)`, and `Models` wraps it as an OAuth error.
#[must_use]
pub fn oauth_error(message: impl Into<String>) -> ModelsError {
    ModelsError::new(ModelsErrorCode::Oauth, message)
}

/// A response whose body has been read, which is what every flow here consumes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthResponse {
    /// `response.status`.
    pub status: u16,
    /// `response.statusText`, as the server sent it.
    pub status_text: String,
    /// `response.headers`, lowercased names.
    pub headers: crate::headers::Headers,
    /// `await response.text()`.
    pub body: String,
}

impl OAuthResponse {
    /// `response.ok`.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// `await response.json()`, or `None` when the body is not JSON.
    #[must_use]
    pub fn json(&self) -> Option<JsonValue> {
        JsonValue::parse(&self.body).ok()
    }
}

/// One request, with the body read and a transport failure turned into a flow error.
///
/// The original passes `fetch(url, init)` and reads the body immediately, so a completed request and
/// its body are one value here. A non-2xx status is *not* an error: the flows branch on it and build
/// their messages from the body.
///
/// # Errors
///
/// Returns `Login cancelled` for an aborted request and the transport's message otherwise.
pub async fn send(
    context: &OAuthContext,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: String,
    timeout_ms: Option<u64>,
) -> Result<OAuthResponse, ModelsError> {
    let mut record = OrderedMap::new();
    for (name, value) in headers {
        record.insert(*name, (*value).to_string());
    }
    let mut request = HttpRequest::post(url, record, body);
    request.method = method.to_string();
    request.timeout = timeout_ms.map(Duration::from_millis);
    request.cancel = context.cancel.clone();
    let response = context
        .http
        .send(request)
        .await
        .map_err(|error| match error {
            HttpError::Aborted => oauth_error(LOGIN_CANCELLED),
            other => oauth_error(format_thrown_error(&other.message())),
        })?;
    let headers = response.headers.clone();
    let body = read_body(response.body).await;
    if context.is_cancelled() {
        return Err(oauth_error(LOGIN_CANCELLED));
    }
    Ok(OAuthResponse {
        status: response.status,
        status_text: response.status_text,
        headers,
        body,
    })
}

/// `formUrlEncode`: `new URLSearchParams(fields).toString()`.
#[must_use]
pub fn form_body(fields: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in fields {
        serializer.append_pair(name, value);
    }
    serializer.finish()
}

/// `new URLSearchParams(fields).toString()` appended to `base` as its query.
#[must_use]
pub fn with_query(base: &str, fields: &[(&str, &str)]) -> String {
    format!("{base}?{}", form_body(fields))
}

/// `formatErrorDetails` for the error kinds that reach it.
///
/// The original walks `name`, `message`, `code`, `errno`, `cause` and `stack`. A Rust error has no V8
/// stack, so the `; stack=` segment is absent; every other segment is the original's.
#[must_use]
pub fn format_thrown_error(message: &str) -> String {
    format!("Error: {message}")
}

/// The `Number.isFinite(value) && value > 0` gate the flows apply to `interval`/`expires_in`.
#[must_use]
pub fn positive_number(value: Option<&JsonValue>) -> Option<f64> {
    value
        .and_then(JsonValue::as_number)
        .map(JsNumber::get)
        .filter(|number| number.is_finite() && *number > 0.0)
}

async fn read_body(mut body: crate::http::BodyStream) -> String {
    let mut text = Vec::new();
    while let Some(chunk) = body.recv().await {
        match chunk {
            Ok(chunk) => text.extend_from_slice(&chunk),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&text).into_owned()
}

/// Resolves when the context's login token is cancelled, `signal.aborted` as an awaitable.
///
/// A [`CancelToken`] is a one-way flag with no notification, so this polls; it exists for the two
/// flows that race a browser callback against a prompt and have no other wake-up for a cancellation.
pub async fn wait_cancelled(context: &OAuthContext) {
    while !context.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
