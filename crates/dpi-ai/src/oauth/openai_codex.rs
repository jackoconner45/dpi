// The OpenAI Codex (ChatGPT OAuth) flow: `packages/ai/src/auth/oauth/openai-codex.ts`.
//
// Two login methods against `auth.openai.com`: a PKCE browser callback on the fixed port 1455 (the
// Codex CLI registers it, so a taken port falls back to the pasted redirect URL), and a device-code
// grant that exchanges the device's authorization code for tokens. The refresh token rotates on every
// refresh.
//
// The credential this flow stores is more than a token pair: the ChatGPT account id is read out of
// the access token's `https://api.openai.com/auth` claim (and a token without it is refused), so the
// login validates the JWT and stores the id beside the tokens.
//
// `createState` draws `randomBytes(16)` and hex-encodes it, which is the original's only use of
// `node:crypto` outside PKCE; here it is the injected [`OAuthRandom`]. The browser is not opened here:
// the flow reports the authorization URL and the host opens it.

use async_trait::async_trait;
use dpi_ai_core::Extra;
use dpi_ai_core::json::{JsonObject, JsonValue};

use crate::auth::{
    AuthEvent, AuthInteraction, AuthPrompt, AuthSelectOption, LoginOptions, ModelAuth, ModelsError,
    OAuthAuth, OAuthToken, Signal,
};
use crate::oauth::callback_server::{
    CallbackOrManual, OAuthCallbackServerOptions, parse_authorization_input,
    start_oauth_callback_server, wait_for_callback_or_manual_input,
};
use crate::oauth::device_code::{
    DeviceCodePoll, DeviceCodePollOptions, DeviceCodePollResult, poll_oauth_device_code_flow,
};
use crate::oauth::pkce::{Pkce, generate_pkce};
use crate::oauth::runtime::{
    OAuthContext, OAuthResponse, form_body, oauth_error, send, with_query,
};

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTH_BASE_URL: &str = "https://auth.openai.com";
const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const DEVICE_USER_CODE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
const DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
const DEVICE_VERIFICATION_URI: &str = "https://auth.openai.com/codex/device";
const DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";
const DEVICE_CODE_TIMEOUT_SECONDS: f64 = 15.0 * 60.0;
const CALLBACK_PORT: u16 = 1455;
const CALLBACK_PATH: &str = "/auth/callback";
const BROWSER_LOGIN_METHOD: &str = "browser";
const DEVICE_CODE_LOGIN_METHOD: &str = "device_code";
const SCOPE: &str = "openid profile email offline_access";
const JWT_CLAIM_PATH: &str = "https://api.openai.com/auth";
const DEFAULT_ORIGINATOR: &str = "dpi";
const BROWSER_INSTRUCTIONS: &str = "A browser window should open. Complete login to finish.";
const LOGIN_MESSAGE: &str =
    "Complete login in your browser, or paste the authorization code / redirect URL here:";

/// `openaiCodexOAuth`: the Codex flow, over one [`OAuthContext`].
#[derive(Clone)]
pub struct OpenAICodexOAuth {
    context: OAuthContext,
}

impl OpenAICodexOAuth {
    /// The flow over `context`.
    #[must_use]
    pub fn new(context: OAuthContext) -> Self {
        Self { context }
    }
}

/// `OAuthToken` in the original's local sense: the token triple before the account id is added.
struct AccessToken {
    access: String,
    refresh: String,
    expires: f64,
}

/// `DeviceAuthInfo`: the device grant's identifiers.
struct DeviceAuthInfo {
    device_auth_id: String,
    user_code: String,
    interval_seconds: f64,
}

/// `DeviceTokenSuccess`: the authorization code the device grant yields.
struct DeviceTokenSuccess {
    authorization_code: String,
    code_verifier: String,
}

#[async_trait]
impl OAuthAuth for OpenAICodexOAuth {
    fn name(&self) -> &str {
        "OpenAI (ChatGPT Plus/Pro)"
    }

    fn is_subscription(&self) -> bool {
        true
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        let method = interaction
            .prompt(&AuthPrompt::Select {
                message: "Select OpenAI Codex login method:".to_string(),
                options: vec![
                    AuthSelectOption {
                        id: BROWSER_LOGIN_METHOD.to_string(),
                        label: "Browser login (default)".to_string(),
                        description: None,
                    },
                    AuthSelectOption {
                        id: DEVICE_CODE_LOGIN_METHOD.to_string(),
                        label: "Device code login (headless)".to_string(),
                        description: None,
                    },
                ],
            })
            .await?;
        match method.as_str() {
            DEVICE_CODE_LOGIN_METHOD => self.login_device_code(interaction).await,
            BROWSER_LOGIN_METHOD => {
                let originator = options
                    .and_then(|options| options.agent_name.clone())
                    .unwrap_or_else(|| DEFAULT_ORIGINATOR.to_string());
                self.login_browser(interaction, &originator).await
            }
            other => Err(oauth_error(format!(
                "Unknown OpenAI Codex login method: {other}"
            ))),
        }
    }

    async fn refresh(
        &self,
        token: &OAuthToken,
        signal: &Signal,
    ) -> Result<OAuthToken, ModelsError> {
        signal.check()?;
        let body = form_body(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &token.refresh),
            ("client_id", CLIENT_ID),
        ]);
        let response = send(&self.context, "POST", TOKEN_URL, FORM_HEADERS, body, None)
            .await
            .map_err(|error| {
                oauth_error(format!(
                    "OpenAI Codex token refresh error: {}",
                    error.message
                ))
            })?;
        let refreshed = self.read_token_response(&response, "refresh")?;
        self.credentials_from_token(refreshed)
    }

    async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
        Ok(ModelAuth {
            api_key: Some(token.access.clone()),
            ..ModelAuth::default()
        })
    }
}

impl OpenAICodexOAuth {
    /// The browser method: the PKCE authorization URL, the callback or pasted redirect, the exchange.
    async fn login_browser(
        &self,
        interaction: &dyn AuthInteraction,
        originator: &str,
    ) -> Result<OAuthToken, ModelsError> {
        let pkce = generate_pkce(self.context.random.as_ref());
        let state = create_state(self.context.random.as_ref());
        let auth_url = authorization_url(&pkce, &state, originator);
        // Port 1455 is shared with the Codex CLI; when it is taken, the pasted redirect URL is the
        // way back, so a bind failure is not an error here.
        let callback = start_oauth_callback_server(
            OAuthCallbackServerOptions {
                provider_name: "OpenAI".to_string(),
                host: callback_host(&self.context),
                port: CALLBACK_PORT,
                path: CALLBACK_PATH.to_string(),
                redirect_host: None,
                state: Some(state.clone()),
                complete: std::sync::Arc::new(|code: String| Box::pin(async move { Ok(code) })),
                timeout_ms: None,
            },
            &self.context,
        )
        .await
        .ok();

        interaction.notify(AuthEvent::AuthUrl {
            url: auth_url,
            instructions: Some(BROWSER_INSTRUCTIONS.to_string()),
        });

        let result = async {
            let settled = wait_for_callback_or_manual_input(
                interaction,
                callback.as_ref(),
                LOGIN_MESSAGE,
                REDIRECT_URI.to_string(),
                self.context.cancel.as_ref(),
            )
            .await?;
            let code = match settled {
                CallbackOrManual::Callback(code) => Some(code),
                CallbackOrManual::Manual(input) => {
                    let (code, pasted_state) = parse_authorization_input(&input);
                    if let Some(pasted_state) = pasted_state.as_deref()
                        && pasted_state != state
                    {
                        return Err(oauth_error("State mismatch"));
                    }
                    code
                }
            };
            let Some(code) = code else {
                return Err(oauth_error("Missing authorization code"));
            };
            self.exchange_for_credentials(&code, &pkce.verifier, REDIRECT_URI)
                .await
        }
        .await;
        if let Some(callback) = &callback {
            callback.close();
        }
        result
    }

    /// The device grant: usercode, poll, then exchange the device's authorization code.
    async fn login_device_code(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<OAuthToken, ModelsError> {
        let device = self.start_device_auth().await?;
        interaction.notify(AuthEvent::DeviceCode {
            user_code: device.user_code.clone(),
            verification_uri: DEVICE_VERIFICATION_URI.to_string(),
            open_browser_on_confirm: None,
            copy_code_on_confirm: None,
            interval_seconds: Some(dpi_ai_core::JsNumber::new(device.interval_seconds)),
            expires_in_seconds: Some(dpi_ai_core::JsNumber::new(DEVICE_CODE_TIMEOUT_SECONDS)),
        });
        let poller = CodexDevicePoll {
            context: &self.context,
            device: &device,
        };
        let success = poll_oauth_device_code_flow(
            DeviceCodePollOptions {
                interval_seconds: Some(device.interval_seconds),
                expires_in_seconds: Some(DEVICE_CODE_TIMEOUT_SECONDS),
                wait_before_first_poll: false,
            },
            &poller,
            &self.context,
            &Signal::default(),
        )
        .await?;
        self.exchange_for_credentials(
            &success.authorization_code,
            &success.code_verifier,
            DEVICE_REDIRECT_URI,
        )
        .await
    }

    /// `exchangeAuthorizationCodeForCredentials`: the form exchange plus the account-id check.
    async fn exchange_for_credentials(
        &self,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> Result<OAuthToken, ModelsError> {
        let body = form_body(&[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
        ]);
        let response = send(&self.context, "POST", TOKEN_URL, FORM_HEADERS, body, None)
            .await
            .map_err(|error| {
                if self.context.is_cancelled() {
                    crate::oauth::runtime::oauth_error(crate::oauth::runtime::LOGIN_CANCELLED)
                } else {
                    error
                }
            })?;
        let token = self.read_token_response(&response, "exchange")?;
        self.credentials_from_token(token)
    }

    /// `readTokenResponse`: the status check, then the three required fields.
    fn read_token_response(
        &self,
        response: &OAuthResponse,
        operation: &str,
    ) -> Result<AccessToken, ModelsError> {
        if !response.is_ok() {
            let text = response.body.clone();
            let text = if text.is_empty() {
                response.status_text.clone()
            } else {
                text
            };
            return Err(oauth_error(format!(
                "OpenAI Codex token {operation} failed ({}): {text}",
                response.status
            )));
        }
        let json = response.json().unwrap_or(JsonValue::Null);
        let field = |name: &str| {
            json.get(name)
                .and_then(JsonValue::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let (Some(access), Some(refresh), Some(expires_in)) = (
            field("access_token"),
            field("refresh_token"),
            json.get("expires_in").and_then(JsonValue::as_number),
        ) else {
            return Err(oauth_error(format!(
                "OpenAI Codex token {operation} response missing fields: {}",
                json.to_json_text()
            )));
        };
        Ok(AccessToken {
            access,
            refresh,
            expires: self.context.clock.now_ms() + expires_in.get() * 1000.0,
        })
    }

    /// `credentialsFromToken`: the stored credential, with the account id the token must carry.
    fn credentials_from_token(&self, token: AccessToken) -> Result<OAuthToken, ModelsError> {
        let Some(account_id) = get_account_id(&token.access) else {
            return Err(oauth_error("Failed to extract accountId from token"));
        };
        let mut extra = Extra::new();
        extra.insert("accountId", account_id);
        Ok(OAuthToken {
            access: token.access,
            refresh: token.refresh,
            expires: dpi_ai_core::JsNumber::new(token.expires),
            extra,
        })
    }

    /// `startOpenAICodexDeviceAuth`: the JSON usercode request.
    async fn start_device_auth(&self) -> Result<DeviceAuthInfo, ModelsError> {
        let mut body = JsonObject::new();
        body.insert("client_id", CLIENT_ID);
        let response = send(
            &self.context,
            "POST",
            DEVICE_USER_CODE_URL,
            JSON_HEADERS,
            JsonValue::Object(body).to_json_text(),
            None,
        )
        .await?;
        if !response.is_ok() {
            if response.status == 404 {
                return Err(oauth_error(
                    "OpenAI Codex device code login is not enabled for this server. Use browser login or verify the server URL.",
                ));
            }
            let suffix = if response.body.is_empty() {
                String::new()
            } else {
                format!(": {}", response.body)
            };
            return Err(oauth_error(format!(
                "OpenAI Codex device code request failed with status {}{suffix}",
                response.status
            )));
        }
        let json = response.json().unwrap_or(JsonValue::Null);
        // GitHub-style servers report `interval` as a string; `Number(interval.trim())` accepts both.
        let interval_seconds = json.get("interval").and_then(|value| match value {
            JsonValue::Number(number) => Some(number.get()),
            JsonValue::String(text) => crate::js::trim(text).parse::<f64>().ok(),
            _ => None,
        });
        let device_auth_id = json.get("device_auth_id").and_then(JsonValue::as_str);
        let user_code = json.get("user_code").and_then(JsonValue::as_str);
        let (Some(device_auth_id), Some(user_code), Some(interval_seconds)) =
            (device_auth_id, user_code, interval_seconds)
        else {
            return Err(oauth_error(format!(
                "Invalid OpenAI Codex device code response: {}",
                json.to_json_text()
            )));
        };
        if device_auth_id.is_empty()
            || user_code.is_empty()
            || !interval_seconds.is_finite()
            || interval_seconds < 0.0
        {
            return Err(oauth_error(format!(
                "Invalid OpenAI Codex device code response: {}",
                json.to_json_text()
            )));
        }
        Ok(DeviceAuthInfo {
            device_auth_id: device_auth_id.to_string(),
            user_code: user_code.to_string(),
            interval_seconds,
        })
    }
}

/// `pollOpenAICodexDeviceAuth`'s `poll`: one JSON token request, mapped to a poll result.
struct CodexDevicePoll<'a> {
    context: &'a OAuthContext,
    device: &'a DeviceAuthInfo,
}

#[async_trait]
impl DeviceCodePoll<DeviceTokenSuccess> for CodexDevicePoll<'_> {
    async fn poll(&self) -> DeviceCodePollResult<DeviceTokenSuccess> {
        let mut body = JsonObject::new();
        body.insert("device_auth_id", self.device.device_auth_id.as_str());
        body.insert("user_code", self.device.user_code.as_str());
        let response = match send(
            self.context,
            "POST",
            DEVICE_TOKEN_URL,
            JSON_HEADERS,
            JsonValue::Object(body).to_json_text(),
            None,
        )
        .await
        {
            Ok(response) => response,
            // A cancelled login is reported by the poll loop's own cancellation check; an `Err` here
            // is a transport failure the original lets escape as a rejected promise.
            Err(error) => {
                return DeviceCodePollResult::Failed {
                    message: error.message,
                };
            }
        };
        if response.is_ok() {
            let json = response.json().unwrap_or(JsonValue::Null);
            let authorization_code = json
                .get("authorization_code")
                .and_then(JsonValue::as_str)
                .filter(|value| !value.is_empty());
            let code_verifier = json
                .get("code_verifier")
                .and_then(JsonValue::as_str)
                .filter(|value| !value.is_empty());
            return match (authorization_code, code_verifier) {
                (Some(authorization_code), Some(code_verifier)) => {
                    DeviceCodePollResult::Complete(DeviceTokenSuccess {
                        authorization_code: authorization_code.to_string(),
                        code_verifier: code_verifier.to_string(),
                    })
                }
                _ => DeviceCodePollResult::Failed {
                    message: format!(
                        "Invalid OpenAI Codex device auth token response: {}",
                        json.to_json_text()
                    ),
                },
            };
        }
        if response.status == 403 || response.status == 404 {
            return DeviceCodePollResult::Pending;
        }
        // `{ error: string | { code?: string } }`, whichever the server sent.
        let error_code = response.json().and_then(|json| {
            let error = json.get("error")?;
            match error {
                JsonValue::String(text) => Some(text.clone()),
                other => other
                    .get("code")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string),
            }
        });
        match error_code.as_deref() {
            Some("deviceauth_authorization_pending") => DeviceCodePollResult::Pending,
            Some("slow_down") => DeviceCodePollResult::SlowDown {
                interval_seconds: None,
            },
            _ => {
                let suffix = if response.body.is_empty() {
                    String::new()
                } else {
                    format!(": {}", response.body)
                };
                DeviceCodePollResult::Failed {
                    message: format!(
                        "OpenAI Codex device auth failed with status {}{suffix}",
                        response.status
                    ),
                }
            }
        }
    }
}

/// The two headers every Codex request that is JSON carries.
const JSON_HEADERS: &[(&str, &str)] = &[("Content-Type", "application/json")];

/// The one header the form requests carry.
const FORM_HEADERS: &[(&str, &str)] = &[("Content-Type", "application/x-www-form-urlencoded")];

/// `createState`: 16 random bytes, hex.
fn create_state(random: &dyn crate::oauth::runtime::OAuthRandom) -> String {
    random
        .bytes(16)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `createAuthorizationFlow`: the Codex authorize URL, parameter for parameter in the original's order.
fn authorization_url(pkce: &Pkce, state: &str, originator: &str) -> String {
    let mut fields = vec![
        ("response_type", "code".to_string()),
        ("client_id", CLIENT_ID.to_string()),
        ("redirect_uri", REDIRECT_URI.to_string()),
        ("scope", SCOPE.to_string()),
        ("code_challenge", pkce.challenge.clone()),
        ("code_challenge_method", "S256".to_string()),
        ("state", state.to_string()),
        ("id_token_add_organizations", "true".to_string()),
        ("codex_cli_simplified_flow", "true".to_string()),
        ("originator", originator.to_string()),
    ];
    let pairs: Vec<(&str, &str)> = fields
        .iter_mut()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    with_query(AUTHORIZE_URL, &pairs)
}

/// `getAccountId`: the `chatgpt_account_id` claim, or `None` when the token is not a JWT or lacks it.
fn get_account_id(access_token: &str) -> Option<String> {
    let payload = decode_jwt(access_token)?;
    payload
        .get(JWT_CLAIM_PATH)
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(JsonValue::as_str)
        .filter(|account_id| !account_id.is_empty())
        .map(str::to_string)
}

/// `decodeJwt`: the middle segment of a three-part token, decoded as base64 and parsed.
fn decode_jwt(token: &str) -> Option<JsonValue> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let decoded = atob(parts[1])?;
    let text = String::from_utf8(decoded).ok()?;
    JsonValue::parse(&text).ok()
}

/// `atob`: WHATWG forgiving-base64, which is what Node implements.
///
/// Whitespace is ignored, missing padding is tolerated, and anything outside the standard alphabet
/// (including the url-safe `-`/`_`) is an error, so a token that is not base64 makes `decodeJwt`
/// return `null` rather than decode to nonsense.
fn atob(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    let filtered: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if filtered.len() % 4 == 1 {
        return None;
    }
    let mut padded = filtered;
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    base64::engine::general_purpose::STANDARD
        .decode(padded)
        .ok()
}

/// `getCallbackHost`: `getProviderEnvValue("DPI_OAUTH_CALLBACK_HOST") || "127.0.0.1"`.
fn callback_host(context: &OAuthContext) -> String {
    context
        .env_value("DPI_OAUTH_CALLBACK_HOST")
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

/// The `AUTH_BASE_URL` the messages print, kept public so a test and a caller read the same value.
#[must_use]
pub fn auth_base_url() -> &'static str {
    AUTH_BASE_URL
}
