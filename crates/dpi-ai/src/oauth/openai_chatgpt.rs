// Sign in with ChatGPT: `packages/ai/src/auth/oauth/openai-chatgpt.ts`.
//
// A public-client flow with no client secret: every login registers a new client with
// `dynamic_agent_client`, OpenAI returns the *issued* client id in the callback, and that id is stored
// with the credential because the refresh cannot happen without it. The resulting user access token
// goes straight to `api.openai.com`, and the grant must carry `chatgpt.tokens.use.direct` or the
// login is refused.
//
// The callback server is this flow's own (the messages differ from the shared one), on the fixed port
// 1455. A taken port is an error here rather than a fallback, because a browser redirect would
// otherwise reach whatever else holds the port - another pending login, or the Codex CLI - which
// rejects it as a state mismatch and leaves this login waiting forever.
//
// The flow reports the authorization URL and the host opens it; it also races the browser callback
// against a pasted redirect URL, which is the only way in when the browser runs elsewhere.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai_core::Extra;
use dpi_ai_core::json::JsonValue;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use crate::auth::{
    AuthEvent, AuthInteraction, AuthPrompt, LoginOptions, ModelAuth, ModelsError, OAuthAuth,
    OAuthToken, Signal,
};
use crate::oauth::oauth_page::{oauth_error_html, oauth_success_html};
use crate::oauth::pkce::generate_pkce;
use crate::oauth::runtime::{
    LOGIN_CANCELLED, OAuthContext, OAuthResponse, form_body, oauth_error, send, wait_cancelled,
    with_query,
};
use crate::oauth::trusted_url::{parse_pasted, query_param};

/// Every login registers a new client with this id; OpenAI returns the issued one in the callback.
const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
const AGENT_NAME_HINT: &str = "dpi";
const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const RESOURCE: &str = "https://api.openai.com/v1";
const CALLBACK_PORT: u16 = 1455;
const CALLBACK_PATH: &str = "/auth/callback";
const REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";
const DIRECT_TOKEN_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// Refresh this long before the real expiry so a request never starts with a token about to expire.
const EXPIRY_MARGIN_MS: f64 = 3.0 * 60.0 * 1000.0;
const BROWSER_INSTRUCTIONS: &str = "Complete sign-in in your browser. If the callback does not complete, paste the final redirect URL here.";
const LOGIN_MESSAGE: &str = "Complete login in your browser, or paste the final redirect URL here:";

/// `openaiChatGPTOAuth`: the ChatGPT flow, over one [`OAuthContext`].
#[derive(Clone)]
pub struct OpenAIChatGPTOAuth {
    context: OAuthContext,
}

impl OpenAIChatGPTOAuth {
    /// The flow over `context`.
    #[must_use]
    pub fn new(context: OAuthContext) -> Self {
        Self { context }
    }
}

/// `AuthorizationResult`: the code and the client id the callback registration returned.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AuthorizationResult {
    code: String,
    client_id: String,
}

#[async_trait]
impl OAuthAuth for OpenAIChatGPTOAuth {
    fn name(&self) -> &str {
        "OpenAI (ChatGPT subscription)"
    }

    fn is_subscription(&self) -> bool {
        true
    }

    fn login_label(&self) -> Option<&str> {
        Some("Sign in with ChatGPT")
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        let host_id = agent_host_id(options.and_then(|options| options.device_id.as_deref()))?;
        let agent_name = options
            .and_then(|options| options.agent_name.as_deref())
            .unwrap_or(AGENT_NAME_HINT);
        let pkce = generate_pkce(self.context.random.as_ref());
        let state = random_value(self.context.random.as_ref());
        let nonce = random_value(self.context.random.as_ref());
        // Without this server the browser's callback would reach whatever else holds the port, so a
        // bind failure is reported instead of being retried elsewhere.
        let callback = start_callback_server(
            state.clone(),
            &callback_host(&self.context),
        )
        .await
        .map_err(|error| match error {
            CallbackStartFailure::AddressInUse => oauth_error(format!(
                "Port {CALLBACK_PORT} is in use, probably by an unfinished login in another dpi session or by the Codex CLI. Cancel that login and try again."
            )),
            CallbackStartFailure::Failed(message) => oauth_error(message),
        })?;

        let authorization_url = with_query(
            AUTHORIZE_URL,
            &[
                ("client_id", DYNAMIC_CLIENT_ID),
                ("agent_name_hint", agent_name),
                ("ext_agent_host_id", &host_id),
                ("response_type", "code"),
                ("redirect_uri", REDIRECT_URI),
                ("resource", RESOURCE),
                ("scope", SCOPE),
                ("state", &state),
                ("code_challenge", &pkce.challenge),
                ("code_challenge_method", "S256"),
                ("nonce", &nonce),
            ],
        );
        interaction.notify(AuthEvent::AuthUrl {
            url: authorization_url,
            instructions: Some(BROWSER_INSTRUCTIONS.to_string()),
        });

        let prompt = AuthPrompt::ManualCode {
            message: LOGIN_MESSAGE.to_string(),
            placeholder: Some(REDIRECT_URI.to_string()),
        };
        let manual = interaction.prompt(&prompt);
        tokio::pin!(manual);
        let result = tokio::select! {
            waited = callback.wait() => {
                let result = waited?;
                match result {
                    Some(result) => Ok(result),
                    // The server was closed without a callback; the prompt is what is left.
                    None => pull_manual_input(manual.as_mut(), &state).await,
                }
            }
            input = &mut manual => manual_to_result(input?, &state),
            () = wait_cancelled(&self.context) => Err(oauth_error(LOGIN_CANCELLED)),
        };
        callback.close();
        let result = result?;
        interaction.notify(AuthEvent::Progress {
            message: "Exchanging authorization code for tokens...".to_string(),
        });
        self.exchange_authorization_code(&result.code, &pkce.verifier, &result.client_id)
            .await
    }

    async fn refresh(
        &self,
        token: &OAuthToken,
        signal: &Signal,
    ) -> Result<OAuthToken, ModelsError> {
        signal.check()?;
        let client_id = token
            .extra
            .get("clientId")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|client_id| !client_id.is_empty())
            .ok_or_else(|| {
                oauth_error(
                    "Stored OpenAI OAuth credential does not contain an issued client ID; reconnect ChatGPT",
                )
            })?
            .to_string();
        let response = send(
            &self.context,
            "POST",
            TOKEN_URL,
            TOKEN_HEADERS,
            form_body(&[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("refresh_token", &token.refresh),
                ("resource", RESOURCE),
            ]),
            None,
        )
        .await?;
        self.credential_from_response(&response, &client_id)
    }

    async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
        Ok(ModelAuth {
            api_key: Some(token.access.clone()),
            ..ModelAuth::default()
        })
    }
}

impl OpenAIChatGPTOAuth {
    /// `exchangeAuthorizationCode`: the token request, the ID-token presence check, the credential.
    async fn exchange_authorization_code(
        &self,
        code: &str,
        verifier: &str,
        client_id: &str,
    ) -> Result<OAuthToken, ModelsError> {
        let response = send(
            &self.context,
            "POST",
            TOKEN_URL,
            TOKEN_HEADERS,
            form_body(&[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("code", code),
                ("code_verifier", verifier),
                ("redirect_uri", REDIRECT_URI),
                ("resource", RESOURCE),
            ]),
            None,
        )
        .await?;
        let json = self.token_object(&response)?;
        // dpi does not use the ID token to identify the user; its presence is part of the response
        // contract the original checks.
        let id_token = json
            .get("id_token")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|id_token| !id_token.is_empty());
        if id_token.is_none() {
            return Err(oauth_error(
                "OpenAI OAuth token response did not contain an ID token",
            ));
        }
        self.credential_from_object(&json, client_id)
    }

    /// `requestToken`'s status check and JSON read.
    fn token_object(&self, response: &OAuthResponse) -> Result<JsonValue, ModelsError> {
        if !response.is_ok() {
            let body = if response.body.is_empty() {
                response.status_text.clone()
            } else {
                response.body.clone()
            };
            return Err(oauth_error(format!(
                "OpenAI OAuth token request failed ({}): {body}",
                response.status
            )));
        }
        match response.json() {
            Some(json @ JsonValue::Object(_)) => Ok(json),
            _ => Err(oauth_error("OpenAI OAuth token response must be an object")),
        }
    }

    /// The exchange's credential: the token response plus the issued client id.
    fn credential_from_response(
        &self,
        response: &OAuthResponse,
        client_id: &str,
    ) -> Result<OAuthToken, ModelsError> {
        let json = self.token_object(response)?;
        self.credential_from_object(&json, client_id)
    }

    /// `credentialFromTokenResponse`: the four required members, the granted scope, and the expiry.
    fn credential_from_object(
        &self,
        json: &JsonValue,
        client_id: &str,
    ) -> Result<OAuthToken, ModelsError> {
        let require = |field: &str| -> Result<String, ModelsError> {
            json.get(field)
                .and_then(JsonValue::as_str)
                .map(str::to_string)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    oauth_error(format!("OpenAI OAuth token response has invalid {field}"))
                })
        };
        let access = require("access_token")?;
        let refresh = require("refresh_token")?;
        let scope = require("scope")?;
        let expires_in = match json.get("expires_in").and_then(JsonValue::as_number) {
            Some(expires_in) if expires_in.get().is_finite() && expires_in.get() > 0.0 => {
                expires_in.get()
            }
            _ => {
                return Err(oauth_error(
                    "OpenAI OAuth token response has invalid expires_in",
                ));
            }
        };
        let scopes: Vec<String> = crate::js::trim(&scope)
            .split_whitespace()
            .map(str::to_string)
            .collect();
        if !scopes.iter().any(|scope| scope == DIRECT_TOKEN_SCOPE) {
            return Err(oauth_error(format!(
                "OpenAI OAuth grant did not include {DIRECT_TOKEN_SCOPE}"
            )));
        }
        let mut extra = Extra::new();
        extra.insert("clientId", client_id);
        extra.insert(
            "scopes",
            JsonValue::Array(scopes.into_iter().map(JsonValue::String).collect()),
        );
        Ok(OAuthToken {
            access,
            refresh,
            expires: dpi_ai_core::JsNumber::new(
                self.context.clock.now_ms() + expires_in * 1000.0 - EXPIRY_MARGIN_MS,
            ),
            extra,
        })
    }
}

/// `authorizationResultFromManualInput`: a pasted redirect URL, checked against the callback path.
fn manual_to_result(
    input: String,
    expected_state: &str,
) -> Result<AuthorizationResult, ModelsError> {
    let Some(url) = parse_pasted(&input) else {
        return Err(oauth_error("Paste the full callback URL from the browser"));
    };
    let expected = url::Url::parse(REDIRECT_URI).expect("the redirect URI is a URL");
    if url.origin() != expected.origin() || url.path() != expected.path() {
        return Err(oauth_error(format!(
            "The pasted callback URL must start with {REDIRECT_URI}"
        )));
    }
    if let Some(error) = query_param(&url, "error") {
        return Err(oauth_error(format!(
            "ChatGPT authorization failed: {error}"
        )));
    }
    authorization_result_from_callback(&url, expected_state)
}

/// The pasted-input branch of the race, taken when the callback server closed without a value.
async fn pull_manual_input(
    manual: std::pin::Pin<&mut impl std::future::Future<Output = Result<String, ModelsError>>>,
    expected_state: &str,
) -> Result<AuthorizationResult, ModelsError> {
    let input = manual.await?;
    manual_to_result(input, expected_state)
}

/// `authorizationResultFromCallback`: the four parameters in the order the original checks them.
fn authorization_result_from_callback(
    url: &url::Url,
    expected_state: &str,
) -> Result<AuthorizationResult, ModelsError> {
    let Some(code) = query_param(url, "code") else {
        return Err(oauth_error("Missing authorization code"));
    };
    let Some(state) = query_param(url, "state") else {
        return Err(oauth_error("Missing OAuth state"));
    };
    if state != expected_state {
        return Err(oauth_error("OAuth state mismatch"));
    }
    let client_id = query_param(url, "client_id")
        .map(|client_id| crate::js::trim(&client_id).to_string())
        .filter(|client_id| !client_id.is_empty());
    let Some(client_id) = client_id else {
        return Err(oauth_error(
            "OpenAI OAuth registration callback did not contain an issued client ID",
        ));
    };
    Ok(AuthorizationResult { code, client_id })
}

/// `agentHostId`: `urn:uuid:<lower-cased uuid>`, or the refusal the flow reports before authorization.
fn agent_host_id(device_id: Option<&str>) -> Result<String, ModelsError> {
    let Some(device_id) = device_id.filter(|device_id| is_uuid(device_id)) else {
        return Err(oauth_error(
            "Sign in with ChatGPT requires a device ID (UUID) for this installation",
        ));
    };
    Ok(format!("urn:uuid:{}", device_id.to_lowercase()))
}

/// `UUID_PATTERN`: eight, four, four, four, twelve hexadecimal digits.
fn is_uuid(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    if groups.len() != 5 {
        return false;
    }
    let lengths = [8, 4, 4, 4, 12];
    groups.iter().zip(lengths).all(|(group, length)| {
        group.len() == length && group.chars().all(|c| c.is_ascii_hexdigit())
    })
}

/// `randomValue`: 32 random bytes in unpadded base64url.
fn random_value(random: &dyn crate::oauth::runtime::OAuthRandom) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random.bytes(32))
}

/// `getProviderEnvValue("DPI_OAUTH_CALLBACK_HOST") || "127.0.0.1"`.
fn callback_host(context: &OAuthContext) -> String {
    context
        .env_value("DPI_OAUTH_CALLBACK_HOST")
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

/// The two headers every token request carries, in the original's order.
const TOKEN_HEADERS: &[(&str, &str)] = &[
    ("accept", "application/json"),
    ("content-type", "application/x-www-form-urlencoded"),
];

/// Why the callback server could not bind.
enum CallbackStartFailure {
    /// `EADDRINUSE`, which the flow reports with its own message.
    AddressInUse,
    /// Any other failure.
    Failed(String),
}

/// The flow's own callback server: the port is fixed and the page messages are this flow's.
struct ChatGptCallbackServer {
    outcome: Arc<CallbackOutcome>,
}

struct CallbackOutcome {
    settled: AtomicBool,
    result: Mutex<Option<Result<Option<AuthorizationResult>, ModelsError>>>,
    notify: Notify,
    shutdown: Notify,
    /// Set when the wait is decided; a `Notify` does not store a permit, so the accept loop checks
    /// this before parking again.
    shutting_down: AtomicBool,
}

impl CallbackOutcome {
    fn finish(&self, result: Result<Option<AuthorizationResult>, ModelsError>) {
        if self.settled.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.result.lock().expect("not poisoned") = Some(result);
        self.notify.notify_waiters();
    }

    fn take(&self) -> Option<Result<Option<AuthorizationResult>, ModelsError>> {
        self.result.lock().expect("not poisoned").clone()
    }
}

impl ChatGptCallbackServer {
    async fn wait(&self) -> Result<Option<AuthorizationResult>, ModelsError> {
        loop {
            if let Some(result) = self.outcome.take() {
                return result;
            }
            self.outcome.notify.notified().await;
        }
    }

    fn close(&self) {
        self.outcome.finish(Ok(None));
        self.outcome.shutting_down.store(true, Ordering::SeqCst);
        self.outcome.shutdown.notify_waiters();
    }
}

/// `startCallbackServer`: bind port 1455 and accept one authorization callback.
async fn start_callback_server(
    expected_state: String,
    host: &str,
) -> Result<ChatGptCallbackServer, CallbackStartFailure> {
    let listener = TcpListener::bind((host, CALLBACK_PORT))
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AddrInUse {
                CallbackStartFailure::AddressInUse
            } else {
                CallbackStartFailure::Failed(error.to_string())
            }
        })?;
    let outcome = Arc::new(CallbackOutcome {
        settled: AtomicBool::new(false),
        result: Mutex::new(None),
        notify: Notify::new(),
        shutdown: Notify::new(),
        shutting_down: AtomicBool::new(false),
    });
    let accept_outcome = Arc::clone(&outcome);
    tokio::spawn(async move {
        loop {
            if accept_outcome.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let connection_outcome = Arc::clone(&accept_outcome);
                        let state = expected_state.clone();
                        tokio::spawn(async move {
                            handle_connection(connection_outcome, state, stream).await;
                        });
                    }
                    Err(error) => {
                        accept_outcome.finish(Err(oauth_error(error.to_string())));
                        return;
                    }
                },
                () = accept_outcome.shutdown.notified() => return,
            }
        }
    });
    Ok(ChatGptCallbackServer { outcome })
}

/// One connection: the route, the provider error, then the authorization result.
async fn handle_connection(
    outcome: Arc<CallbackOutcome>,
    expected_state: String,
    mut stream: TcpStream,
) {
    let Some(target) = read_target(&mut stream).await else {
        return;
    };
    let Some(url) = url::Url::parse(&format!("http://localhost{target}")).ok() else {
        send_html(
            &mut stream,
            500,
            &oauth_error_html("Internal error while processing the callback.", None),
        )
        .await;
        return;
    };
    if url.path() != CALLBACK_PATH {
        send_html(
            &mut stream,
            404,
            &oauth_error_html("Callback route not found.", None),
        )
        .await;
        return;
    }
    if let Some(error) = query_param(&url, "error") {
        send_html(
            &mut stream,
            400,
            &oauth_error_html(
                "ChatGPT was not connected.",
                Some(&format!("Error: {error}")),
            ),
        )
        .await;
        outcome.finish(Err(oauth_error(format!(
            "ChatGPT authorization failed: {error}"
        ))));
        return;
    }
    match authorization_result_from_callback(&url, &expected_state) {
        Ok(result) => {
            send_html(
                &mut stream,
                200,
                &oauth_success_html("ChatGPT authentication completed. You can close this window."),
            )
            .await;
            outcome.finish(Ok(Some(result)));
        }
        Err(error) => {
            send_html(&mut stream, 400, &oauth_error_html(&error.message, None)).await;
        }
    }
}

/// `sendHtml`: the status line, the flow's header, the length, and the body.
async fn send_html(stream: &mut TcpStream, status: u16, html: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\ncontent-length: {}\r\n\r\n{html}",
        html.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

/// The request target of an HTTP/1.1 request.
async fn read_target(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if buffer.len() > 16 * 1024 {
            return None;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let head = String::from_utf8_lossy(&buffer);
    head.lines().next()?.split(' ').nth(1).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_uuid_is_an_agent_host_id() {
        assert_eq!(
            agent_host_id(Some("E61BBE28-07EF-466D-8E5D-A344F94AB305")).as_deref(),
            Ok("urn:uuid:e61bbe28-07ef-466d-8e5d-a344f94ab305")
        );
        assert!(agent_host_id(Some("not-a-uuid")).is_err());
        assert!(agent_host_id(None).is_err());
    }

    #[test]
    fn a_pasted_callback_must_be_the_registered_redirect() {
        let state = "the-state";
        assert_eq!(
            manual_to_result(
                format!("{REDIRECT_URI}?code=c&state={state}&client_id=oaiapp"),
                state
            )
            .map(|result| (result.code, result.client_id)),
            Ok(("c".to_string(), "oaiapp".to_string()))
        );
        assert_eq!(
            manual_to_result("just-a-code".to_string(), state)
                .err()
                .map(|error| error.message),
            Some("Paste the full callback URL from the browser".to_string())
        );
        assert_eq!(
            manual_to_result("http://127.0.0.1:1455/other?code=c".to_string(), state)
                .err()
                .map(|error| error.message),
            Some(format!(
                "The pasted callback URL must start with {REDIRECT_URI}"
            ))
        );
    }
}
