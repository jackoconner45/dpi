// The Anthropic OAuth flow (Claude Pro/Max): `packages/ai/src/auth/oauth/anthropic.ts`.
//
// Two login methods: a loopback browser callback on port 53692 (falling back to a free port, and to a
// pasted redirect URL when neither binds), and a headless copy-code method whose redirect URI
// Anthropic renders as `code#state` for the user to paste back. Both exchange the code at
// `platform.claude.com` with the PKCE verifier in the body, and both store the verifier as `state`.
//
// The token expiry keeps a five-minute margin, so a request never starts with a token about to die.

use std::sync::Arc;

use async_trait::async_trait;
use dpi_ai_core::Extra;
use dpi_ai_core::json::{JsonObject, JsonValue};

use crate::auth::{
    AuthInteraction, AuthPrompt, AuthSelectOption, LoginOptions, ModelAuth, ModelsError, OAuthAuth,
    OAuthToken, Signal,
};
use crate::oauth::callback_server::{
    CallbackOrManual, OAuthCallbackServer, OAuthCallbackServerOptions, parse_authorization_input,
    start_oauth_callback_server, wait_for_callback_or_manual_input,
};
use crate::oauth::pkce::generate_pkce;
use crate::oauth::runtime::{OAuthContext, format_thrown_error, oauth_error, send, with_query};

const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
/// Preferred so the port can be forwarded into containers or over SSH; Anthropic accepts any loopback
/// port, so the flow falls back to a free one when this cannot be bound (#10571).
const CALLBACK_PORT: u16 = 53692;
const CALLBACK_PATH: &str = "/callback";
const REDIRECT_URI: &str = "http://localhost:53692/callback";
const COPY_CODE_REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";
const BROWSER_LOGIN_METHOD: &str = "browser";
const COPY_CODE_LOGIN_METHOD: &str = "copy_code";
const SCOPES: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const EXPIRY_MARGIN_MS: f64 = 5.0 * 60.0 * 1000.0;
const REQUEST_TIMEOUT_MS: u64 = 30_000;

const LOGIN_MESSAGE: &str =
    "Complete login in your browser, or paste the authorization code / redirect URL here:";
const BROWSER_INSTRUCTIONS: &str = "Complete login in your browser. If the browser is on another machine, paste the final redirect URL here.";
const COPY_CODE_INSTRUCTIONS: &str =
    "Complete login in your browser, then copy the code Anthropic shows and paste it here.";
const COPY_CODE_MESSAGE: &str = "Paste the code Anthropic shows after you sign in:";

/// `anthropicOAuth`: the Claude Pro/Max flow, over one [`OAuthContext`].
#[derive(Clone)]
pub struct AnthropicOAuth {
    context: OAuthContext,
}

impl AnthropicOAuth {
    /// The flow over `context`.
    #[must_use]
    pub fn new(context: OAuthContext) -> Self {
        Self { context }
    }
}

#[async_trait]
impl OAuthAuth for AnthropicOAuth {
    fn name(&self) -> &str {
        "Anthropic (Claude Pro/Max)"
    }

    fn is_subscription(&self) -> bool {
        true
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        _options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        let method = interaction
            .prompt(&AuthPrompt::Select {
                message: "Select Anthropic login method:".to_string(),
                options: vec![
                    AuthSelectOption {
                        id: BROWSER_LOGIN_METHOD.to_string(),
                        label: "Browser login (default)".to_string(),
                        description: None,
                    },
                    AuthSelectOption {
                        id: COPY_CODE_LOGIN_METHOD.to_string(),
                        label: "Copy code login (headless)".to_string(),
                        description: None,
                    },
                ],
            })
            .await?;
        match method.as_str() {
            COPY_CODE_LOGIN_METHOD => self.login_copy_code(interaction).await,
            BROWSER_LOGIN_METHOD => self.login_browser(interaction).await,
            other => Err(oauth_error(format!(
                "Unknown Anthropic login method: {other}"
            ))),
        }
    }

    async fn refresh(
        &self,
        token: &OAuthToken,
        signal: &Signal,
    ) -> Result<OAuthToken, ModelsError> {
        signal.check()?;
        let body = json_body(&[
            ("grant_type", "refresh_token"),
            ("client_id", CLIENT_ID),
            ("refresh_token", &token.refresh),
        ]);
        let response = send(
            &self.context,
            "POST",
            TOKEN_URL,
            JSON_HEADERS,
            body,
            Some(REQUEST_TIMEOUT_MS),
        )
        .await
        .map_err(|error| {
            oauth_error(format!(
                "Anthropic token refresh request failed. url={TOKEN_URL}; details={}",
                format_thrown_error(&error.message)
            ))
        })?;
        if !response.is_ok() {
            let failure = post_failure(&response);
            return Err(oauth_error(format!(
                "Anthropic token refresh request failed. url={TOKEN_URL}; details={}",
                format_thrown_error(&failure)
            )));
        }
        let data = parse_token_body(&response.body).map_err(|detail| {
            oauth_error(format!(
                "Anthropic token refresh returned invalid JSON. url={TOKEN_URL}; body={}; details={}",
                response.body, detail
            ))
        })?;
        Ok(self.credential_from(data))
    }

    async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
        Ok(ModelAuth {
            api_key: Some(token.access.clone()),
            ..ModelAuth::default()
        })
    }
}

impl AnthropicOAuth {
    /// The browser method: the loopback callback, or the pasted redirect URL when it cannot bind.
    async fn login_browser(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<OAuthToken, ModelsError> {
        let pkce = generate_pkce(self.context.random.as_ref());
        let start = |port: u16| {
            start_oauth_callback_server(
                OAuthCallbackServerOptions {
                    provider_name: "Anthropic".to_string(),
                    host: callback_host(&self.context),
                    port,
                    path: CALLBACK_PATH.to_string(),
                    redirect_host: Some("localhost".to_string()),
                    state: Some(pkce.verifier.clone()),
                    complete: Arc::new(|code: String| Box::pin(async move { Ok(code) })),
                    timeout_ms: None,
                },
                &self.context,
            )
        };
        // Without a callback server, login continues with the pasted redirect URL.
        let callback = match start(CALLBACK_PORT).await {
            Ok(server) => Some(server),
            Err(_) => start(0).await.ok(),
        };
        let redirect_uri = callback.as_ref().map_or_else(
            || REDIRECT_URI.to_string(),
            OAuthCallbackServer::redirect_uri,
        );

        let result = async {
            let auth_url = with_query(
                AUTHORIZE_URL,
                &[
                    ("code", "true"),
                    ("client_id", CLIENT_ID),
                    ("response_type", "code"),
                    ("redirect_uri", &redirect_uri),
                    ("scope", SCOPES),
                    ("code_challenge", &pkce.challenge),
                    ("code_challenge_method", "S256"),
                    ("state", &pkce.verifier),
                ],
            );
            interaction.notify(crate::auth::AuthEvent::AuthUrl {
                url: auth_url,
                instructions: Some(BROWSER_INSTRUCTIONS.to_string()),
            });

            let settled = wait_for_callback_or_manual_input(
                interaction,
                callback.as_ref(),
                LOGIN_MESSAGE,
                redirect_uri.clone(),
                self.context.cancel.as_ref(),
            )
            .await?;
            let (code, state) = match settled {
                CallbackOrManual::Callback(code) => (Some(code), pkce.verifier.clone()),
                CallbackOrManual::Manual(input) => {
                    let (code, state) = parse_authorization_input(&input);
                    if let Some(state) = state.as_deref()
                        && state != pkce.verifier
                    {
                        return Err(oauth_error("OAuth state mismatch"));
                    }
                    (code, state.unwrap_or_else(|| pkce.verifier.clone()))
                }
            };
            let Some(code) = code else {
                return Err(oauth_error("Missing authorization code"));
            };
            interaction.notify(crate::auth::AuthEvent::Progress {
                message: "Exchanging authorization code for tokens...".to_string(),
            });
            self.exchange_authorization_code(&code, &state, &pkce.verifier, &redirect_uri)
                .await
        }
        .await;
        if let Some(callback) = &callback {
            callback.close();
        }
        result
    }

    async fn login_copy_code(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<OAuthToken, ModelsError> {
        let pkce = generate_pkce(self.context.random.as_ref());
        let auth_url = with_query(
            AUTHORIZE_URL,
            &[
                ("code", "true"),
                ("client_id", CLIENT_ID),
                ("response_type", "code"),
                ("redirect_uri", COPY_CODE_REDIRECT_URI),
                ("scope", SCOPES),
                ("code_challenge", &pkce.challenge),
                ("code_challenge_method", "S256"),
                ("state", &pkce.verifier),
            ],
        );
        interaction.notify(crate::auth::AuthEvent::AuthUrl {
            url: auth_url,
            instructions: Some(COPY_CODE_INSTRUCTIONS.to_string()),
        });
        let input = interaction
            .prompt(&AuthPrompt::ManualCode {
                message: COPY_CODE_MESSAGE.to_string(),
                placeholder: Some("code#state".to_string()),
            })
            .await?;
        let (code, state) = parse_authorization_input(&input);
        if let Some(state) = state.as_deref()
            && state != pkce.verifier
        {
            return Err(oauth_error("OAuth state mismatch"));
        }
        let Some(code) = code else {
            return Err(oauth_error("Missing authorization code"));
        };
        interaction.notify(crate::auth::AuthEvent::Progress {
            message: "Exchanging authorization code for tokens...".to_string(),
        });
        self.exchange_authorization_code(
            &code,
            state.as_deref().unwrap_or(&pkce.verifier),
            &pkce.verifier,
            COPY_CODE_REDIRECT_URI,
        )
        .await
    }

    /// `exchangeAuthorizationCode`: the JSON token request and the credential it yields.
    async fn exchange_authorization_code(
        &self,
        code: &str,
        state: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> Result<OAuthToken, ModelsError> {
        let body = json_body(&[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", code),
            ("state", state),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
        ]);
        let response = send(
            &self.context,
            "POST",
            TOKEN_URL,
            JSON_HEADERS,
            body,
            Some(REQUEST_TIMEOUT_MS),
        )
        .await
        .map_err(|error| {
            oauth_error(exchange_failure_message(
                redirect_uri,
                &format_thrown_error(&error.message),
            ))
        })?;
        if !response.is_ok() {
            let failure = post_failure(&response);
            return Err(oauth_error(exchange_failure_message(
                redirect_uri,
                &format_thrown_error(&failure),
            )));
        }
        let data = parse_token_body(&response.body).map_err(|detail| {
            oauth_error(format!(
                "Token exchange returned invalid JSON. url={TOKEN_URL}; body={}; details={}",
                response.body, detail
            ))
        })?;
        Ok(self.credential_from(data))
    }

    /// The credential both the exchange and the refresh produce.
    fn credential_from(&self, data: TokenResponse) -> OAuthToken {
        OAuthToken {
            refresh: data.refresh_token,
            access: data.access_token,
            expires: dpi_ai_core::JsNumber::new(
                self.context.clock.now_ms() + data.expires_in * 1000.0 - EXPIRY_MARGIN_MS,
            ),
            extra: Extra::new(),
        }
    }
}

/// The two headers every Anthropic token request carries.
const JSON_HEADERS: &[(&str, &str)] = &[
    ("Content-Type", "application/json"),
    ("Accept", "application/json"),
];

/// `tokenData`: the fields the flow reads out of a token response.
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    expires_in: f64,
}

/// A JSON body the original writes as an object literal: the fields in the original's order.
fn json_body(fields: &[(&str, &str)]) -> String {
    let mut object = JsonObject::new();
    for (name, value) in fields {
        object.insert(*name, *value);
    }
    JsonValue::Object(object).to_json_text()
}

/// `postJson`'s failure message, which is what `formatErrorDetails` wraps.
fn post_failure(response: &crate::oauth::runtime::OAuthResponse) -> String {
    format!(
        "HTTP request failed. status={}; url={TOKEN_URL}; body={}",
        response.status, response.body
    )
}

/// The exchange's wrapped message, with the same three segments the original prints.
fn exchange_failure_message(redirect_uri: &str, details: &str) -> String {
    format!(
        "Token exchange request failed. url={TOKEN_URL}; redirect_uri={redirect_uri}; response_type=authorization_code; details={details}"
    )
}

/// `JSON.parse(responseBody)`: the three fields, or the parse failure's detail.
fn parse_token_body(body: &str) -> Result<TokenResponse, String> {
    let json = JsonValue::parse(body).map_err(|error| format_thrown_error(&error.to_string()))?;
    let field = |name: &str| {
        json.get(name)
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Ok(TokenResponse {
        access_token: field("access_token"),
        refresh_token: field("refresh_token"),
        expires_in: json
            .get("expires_in")
            .and_then(JsonValue::as_number)
            .map_or(0.0, dpi_ai_core::JsNumber::get),
    })
}

/// `CALLBACK_HOST`: `getProviderEnvValue("DPI_OAUTH_CALLBACK_HOST") || "127.0.0.1"`.
fn callback_host(context: &OAuthContext) -> String {
    context
        .env_value("DPI_OAUTH_CALLBACK_HOST")
        .unwrap_or_else(|| "127.0.0.1".to_string())
}
