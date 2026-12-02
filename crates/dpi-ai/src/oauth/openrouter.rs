// The OpenRouter OAuth PKCE flow: `packages/ai/src/auth/oauth/openrouter.ts`.
//
// OpenRouter exchanges an authorization code for a permanent, user-controlled API key rather than an
// expiring access/refresh pair, so the credential's `refresh` is empty and its `expires` is the last
// representable millisecond: the key never expires and `refresh` returns the credential unchanged.
//
// The callback is a one-shot loopback server on an ephemeral port whose path contains a random UUID
// (OpenRouter sends no `state`, so the unguessable path is what keeps a stray request from completing
// the sign-in), raced against a manual prompt for remote or headless sessions.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dpi_ai_core::Extra;
use dpi_ai_core::json::{JsonObject, JsonValue};

use crate::auth::{
    AuthEvent, AuthInteraction, LoginOptions, ModelAuth, ModelsError, OAuthAuth, OAuthToken, Signal,
};
use crate::oauth::callback_server::{
    CallbackOrManual, OAuthCallbackServerOptions, start_oauth_callback_server,
    wait_for_callback_or_manual_input,
};
use crate::oauth::pkce::generate_pkce;
use crate::oauth::runtime::{LOGIN_CANCELLED, OAuthContext, oauth_error, send, with_query};

const AUTHORIZE_URL: &str = "https://openrouter.ai/auth";
const TOKEN_URL: &str = "https://openrouter.ai/api/v1/auth/keys";
const LOGIN_TIMEOUT_MS: u64 = 5 * 60 * 1000;
const TOKEN_EXCHANGE_TIMEOUT_MS: u64 = 30_000;
/// `Number.MAX_SAFE_INTEGER`: the key never expires.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// `openRouterOAuth`: the OpenRouter flow, over one [`OAuthContext`].
#[derive(Clone)]
pub struct OpenRouterOAuth {
    context: OAuthContext,
}

impl OpenRouterOAuth {
    /// The flow over `context`.
    #[must_use]
    pub fn new(context: OAuthContext) -> Self {
        Self { context }
    }
}

#[async_trait]
impl OAuthAuth for OpenRouterOAuth {
    fn name(&self) -> &str {
        "OpenRouter OAuth"
    }

    fn login_label(&self) -> Option<&str> {
        Some("Sign in with OpenRouter")
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        _options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        let pkce = generate_pkce(self.context.random.as_ref());
        // OpenRouter sends no `state`; the random path keeps stray requests from completing the
        // sign-in.
        let path = format!("/oauth/callback/{}", self.context.random.uuid_v4());
        let context = self.context.clone();
        let verifier = pkce.verifier.clone();
        let callback = start_oauth_callback_server(
            OAuthCallbackServerOptions {
                provider_name: "OpenRouter".to_string(),
                host: callback_host(&self.context),
                port: 0,
                path,
                redirect_host: None,
                state: None,
                complete: Arc::new(move |code: String| {
                    let context = context.clone();
                    let verifier = verifier.clone();
                    Box::pin(async move {
                        exchange_authorization_code(&context, &code, &verifier).await
                    })
                }),
                timeout_ms: Some(LOGIN_TIMEOUT_MS),
            },
            &self.context,
        )
        .await
        .map_err(|error| oauth_error(error.to_string()))?;

        let result = async {
            let redirect_uri = callback.redirect_uri();
            let authorize_url = with_query(
                AUTHORIZE_URL,
                &[
                    ("callback_url", &redirect_uri),
                    ("code_challenge", &pkce.challenge),
                    ("code_challenge_method", "S256"),
                ],
            );
            interaction.notify(AuthEvent::Progress {
                message: format!("Listening for OpenRouter OAuth callback on {redirect_uri}"),
            });
            interaction.notify(AuthEvent::AuthUrl {
                url: authorize_url,
                instructions: Some(
                    "Complete sign-in in your browser. If the browser is on another machine, paste the final redirect URL here."
                        .to_string(),
                ),
            });
            let settled = wait_for_callback_or_manual_input(
                interaction,
                Some(&callback),
                "Complete sign-in in your browser, or paste the authorization code / redirect URL here:",
                redirect_uri,
                self.context.cancel.as_ref(),
            )
            .await?;
            match settled {
                CallbackOrManual::Callback(token) => Ok(token),
                CallbackOrManual::Manual(input) => {
                    let Some(code) = parse_authorization_input(&input) else {
                        return Err(oauth_error("Missing authorization code"));
                    };
                    interaction.notify(AuthEvent::Progress {
                        message: "Exchanging authorization code for an API key...".to_string(),
                    });
                    exchange_authorization_code(&self.context, &code, &pkce.verifier).await
                }
            }
        }
        .await;
        callback.close();
        result
    }

    /// A permanent key has nothing to refresh: the stored credential is returned unchanged.
    async fn refresh(
        &self,
        token: &OAuthToken,
        _signal: &Signal,
    ) -> Result<OAuthToken, ModelsError> {
        Ok(token.clone())
    }

    async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
        Ok(ModelAuth {
            api_key: Some(token.access.clone()),
            ..ModelAuth::default()
        })
    }
}

/// `exchangeAuthorizationCode`: the JSON key exchange, with its own timeout and abort mapping.
async fn exchange_authorization_code(
    context: &OAuthContext,
    code: &str,
    verifier: &str,
) -> Result<OAuthToken, ModelsError> {
    if context.is_cancelled() {
        return Err(oauth_error(LOGIN_CANCELLED));
    }
    let mut body = JsonObject::new();
    body.insert("code", code);
    body.insert("code_verifier", verifier);
    body.insert("code_challenge_method", "S256");
    let request = send(
        context,
        "POST",
        TOKEN_URL,
        &[
            ("accept", "application/json"),
            ("content-type", "application/json"),
        ],
        JsonValue::Object(body).to_json_text(),
        Some(TOKEN_EXCHANGE_TIMEOUT_MS),
    );
    let response = match tokio::time::timeout(
        Duration::from_millis(TOKEN_EXCHANGE_TIMEOUT_MS + 1_000),
        request,
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(_)) if context.is_cancelled() => return Err(oauth_error(LOGIN_CANCELLED)),
        Ok(Err(error)) => {
            if error.message.contains("timed out") {
                return Err(oauth_error("OpenRouter OAuth token exchange timed out"));
            }
            return Err(error);
        }
        Err(_) => return Err(oauth_error("OpenRouter OAuth token exchange timed out")),
    };
    let parsed = response.json();
    if parsed.is_none() && response.is_ok() {
        return Err(oauth_error("OpenRouter OAuth returned invalid JSON"));
    }
    let body = match parsed {
        Some(json @ JsonValue::Object(_)) => json,
        _ => JsonValue::Null,
    };
    if !response.is_ok() {
        let detail = error_detail(&body);
        let suffix = detail.map_or_else(String::new, |detail| format!(": {detail}"));
        return Err(oauth_error(format!(
            "OpenRouter OAuth key exchange failed (HTTP {}){suffix}",
            response.status
        )));
    }
    let key = body
        .get("key")
        .and_then(JsonValue::as_str)
        .filter(|key| !key.is_empty());
    let Some(key) = key else {
        return Err(oauth_error("OpenRouter OAuth response carries no \"key\""));
    };
    Ok(OAuthToken {
        access: key.to_string(),
        refresh: String::new(),
        expires: dpi_ai_core::JsNumber::new(MAX_SAFE_INTEGER),
        extra: Extra::new(),
    })
}

/// `parseAuthorizationInput`: the code in a redirect URL, a query string, or the bare code.
fn parse_authorization_input(input: &str) -> Option<String> {
    let value = crate::js::trim(input);
    if value.is_empty() {
        return None;
    }
    if let Some(url) = crate::oauth::trusted_url::parse_pasted(value) {
        return crate::oauth::trusted_url::query_param(&url, "code");
    }
    if value.contains("code=") {
        return url::form_urlencoded::parse(value.as_bytes())
            .find(|(name, _)| name == "code")
            .map(|(_, value)| value.into_owned());
    }
    Some(value.to_string())
}

/// `errorDetail`: the message a failed exchange's body carries.
fn error_detail(body: &JsonValue) -> Option<String> {
    for key in ["error_description", "message", "error"] {
        if let Some(value) = body.get(key).and_then(JsonValue::as_str) {
            return Some(value.to_string());
        }
    }
    body.get("error")
        .and_then(|error| error.get("message"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
}

/// `getProviderEnvValue("DPI_OAUTH_CALLBACK_HOST") || "127.0.0.1"`.
fn callback_host(context: &OAuthContext) -> String {
    context
        .env_value("DPI_OAUTH_CALLBACK_HOST")
        .unwrap_or_else(|| "127.0.0.1".to_string())
}
