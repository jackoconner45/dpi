// The Meta Model API OAuth flow: `packages/ai/src/auth/oauth/meta.ts`.
//
// RFC 8628 device authorization against `auth.meta.com`, then a second exchange: Meta's identity
// token is not accepted for inference, so it is swapped for a Model API key at the Muse Code key-mint
// endpoint, and keys live about a day. The identity token is stored as `refresh` and the minted key as
// `access`, so the standard OAuth scheduler re-mints the key when it expires with no bespoke renewal
// machinery. The identity token is not renewable (a `refresh_token` grant is a 404 and no
// `refresh_token` is issued), so a `401`/`403` from mint means the session is dead and the user signs
// in again.

use async_trait::async_trait;
use dpi_ai_core::Extra;
use dpi_ai_core::json::JsonValue;

use crate::auth::{
    AuthEvent, AuthInteraction, LoginOptions, ModelAuth, ModelsError, OAuthAuth, OAuthToken, Signal,
};
use crate::oauth::device_code::{
    DeviceCodePoll, DeviceCodePollOptions, DeviceCodePollResult, poll_oauth_device_code_flow,
};
use crate::oauth::runtime::{
    LOGIN_CANCELLED, OAuthContext, form_body, oauth_error, positive_number, send,
};
use crate::oauth::trusted_url::trusted_http_url;

const CLIENT_ID: &str = "1031625952748946";
const DEVICE_AUTHORIZATION_URL: &str = "https://auth.meta.com/oidc/device/authorization/";
const DEVICE_TOKEN_URL: &str = "https://auth.meta.com/oidc/device/token/";
const API_KEY_MINT_URL: &str = "https://api.meta.ai/muse-code/key";
const API_KEY_LIFETIME_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
const REQUEST_TIMEOUT_MS: u64 = 30_000;

/// `metaOAuth`: the Meta flow, over one [`OAuthContext`].
#[derive(Clone)]
pub struct MetaOAuth {
    context: OAuthContext,
}

impl MetaOAuth {
    /// The flow over `context`.
    #[must_use]
    pub fn new(context: OAuthContext) -> Self {
        Self { context }
    }
}

/// `DeviceAuthorization`: the device grant's fields.
struct DeviceAuthorization {
    device_code: String,
    user_code: String,
    verification_uri: String,
    interval_seconds: Option<f64>,
    expires_in_seconds: Option<f64>,
}

#[async_trait]
impl OAuthAuth for MetaOAuth {
    fn name(&self) -> &str {
        "Meta (Muse subscription)"
    }

    fn is_subscription(&self) -> bool {
        true
    }

    fn login_label(&self) -> Option<&str> {
        Some("Sign in with Meta")
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        _options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        let result = async {
            let device = self.start_device_authorization().await?;
            interaction.notify(AuthEvent::DeviceCode {
                user_code: device.user_code.clone(),
                verification_uri: device.verification_uri.clone(),
                open_browser_on_confirm: None,
                copy_code_on_confirm: None,
                interval_seconds: device.interval_seconds.map(dpi_ai_core::JsNumber::new),
                expires_in_seconds: device.expires_in_seconds.map(dpi_ai_core::JsNumber::new),
            });
            let identity_token = self.poll_identity_token(&device).await?;
            interaction.notify(AuthEvent::Progress {
                message: "Enabling Meta Model API access...".to_string(),
            });
            self.mint_api_key(&identity_token).await
        }
        .await;
        match result {
            // An in-flight fetch rejects when the login is cancelled; the login UI matches on this
            // message.
            Err(_) if self.context.is_cancelled() => Err(oauth_error(LOGIN_CANCELLED)),
            other => other,
        }
    }

    async fn refresh(
        &self,
        token: &OAuthToken,
        signal: &Signal,
    ) -> Result<OAuthToken, ModelsError> {
        signal.check()?;
        self.mint_api_key(&token.refresh).await
    }

    async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
        Ok(ModelAuth {
            api_key: Some(token.access.clone()),
            ..ModelAuth::default()
        })
    }
}

impl MetaOAuth {
    /// `startDeviceAuthorization`: the form request against `auth.meta.com`.
    async fn start_device_authorization(&self) -> Result<DeviceAuthorization, ModelsError> {
        let response = send(
            &self.context,
            "POST",
            DEVICE_AUTHORIZATION_URL,
            FORM_HEADERS,
            form_body(&[("client_id", CLIENT_ID)]),
            Some(REQUEST_TIMEOUT_MS),
        )
        .await?;
        let json = response.json();
        if !response.is_ok() {
            return Err(oauth_error(format!(
                "Meta device authorization failed with status {}{}",
                response.status,
                error_detail(json.as_ref())
            )));
        }
        let json = json.as_ref();
        let device_code = json
            .and_then(|json| json.get("device_code"))
            .and_then(JsonValue::as_str)
            .filter(|value| !value.is_empty());
        let user_code = json
            .and_then(|json| json.get("user_code"))
            .and_then(JsonValue::as_str)
            .filter(|value| !value.is_empty());
        // `verification_uri_complete` first: it carries the code, so the browser needs no typing.
        let verification_uri = json
            .and_then(|json| json.get("verification_uri_complete"))
            .and_then(JsonValue::as_str)
            .and_then(trusted_http_url)
            .or_else(|| {
                json.and_then(|json| json.get("verification_uri"))
                    .and_then(JsonValue::as_str)
                    .and_then(trusted_http_url)
            });
        let (Some(device_code), Some(user_code), Some(verification_uri)) =
            (device_code, user_code, verification_uri)
        else {
            let detail = json.map_or_else(|| "null".to_string(), JsonValue::to_json_text);
            return Err(oauth_error(format!(
                "Invalid Meta device authorization response: {detail}"
            )));
        };
        Ok(DeviceAuthorization {
            device_code: device_code.to_string(),
            user_code: user_code.to_string(),
            verification_uri,
            interval_seconds: positive_number(json.and_then(|json| json.get("interval"))),
            expires_in_seconds: positive_number(json.and_then(|json| json.get("expires_in"))),
        })
    }

    /// `pollForIdentityToken`: the device grant's poll, yielding Meta's identity token.
    async fn poll_identity_token(
        &self,
        device: &DeviceAuthorization,
    ) -> Result<String, ModelsError> {
        let poll = IdentityTokenPoll {
            context: &self.context,
            device,
        };
        poll_oauth_device_code_flow(
            DeviceCodePollOptions {
                interval_seconds: device.interval_seconds,
                expires_in_seconds: device.expires_in_seconds,
                wait_before_first_poll: true,
            },
            &poll,
            &self.context,
            &Signal::default(),
        )
        .await
    }

    /// `mintApiKey`: the identity token exchanged for a Model API key.
    async fn mint_api_key(&self, identity_token: &str) -> Result<OAuthToken, ModelsError> {
        // The bearer token is the identity token, so the record is built per request.
        let authorization = format!("Bearer {identity_token}");
        let response = send(
            &self.context,
            "POST",
            API_KEY_MINT_URL,
            &[
                ("Accept", "application/json"),
                ("Authorization", &authorization),
                ("Content-Type", "application/json"),
                ("x-api-version", "1.0.0"),
            ],
            "{}".to_string(),
            Some(REQUEST_TIMEOUT_MS),
        )
        .await?;
        let json = response.json();
        if response.status == 401 || response.status == 403 {
            // The identity token is not renewable; only a fresh device flow helps.
            return Err(oauth_error(format!(
                "Meta session expired (status {}). Run `/login meta` to sign in again.{}",
                response.status,
                error_detail(json.as_ref())
            )));
        }
        if !response.is_ok() {
            return Err(oauth_error(format!(
                "Meta API key mint failed with status {}{}",
                response.status,
                error_detail(json.as_ref())
            )));
        }
        let api_key = json
            .as_ref()
            .and_then(|json| json.get("api_key"))
            .and_then(JsonValue::as_str)
            .filter(|value| !value.is_empty());
        let Some(api_key) = api_key else {
            let action_url = json
                .as_ref()
                .and_then(|json| json.get("action_url"))
                .and_then(JsonValue::as_str)
                .and_then(trusted_http_url);
            let suffix =
                action_url.map_or_else(String::new, |url| format!(" Complete setup at {url}"));
            return Err(oauth_error(format!(
                "Meta did not issue an API key.{suffix}"
            )));
        };
        Ok(OAuthToken {
            refresh: identity_token.to_string(),
            access: api_key.to_string(),
            expires: dpi_ai_core::JsNumber::new(self.context.clock.now_ms() + API_KEY_LIFETIME_MS),
            extra: Extra::new(),
        })
    }
}

/// The two headers the device requests carry.
const FORM_HEADERS: &[(&str, &str)] = &[
    ("Content-Type", "application/x-www-form-urlencoded"),
    ("Accept", "application/json"),
];

/// `errorDetail`: the first of four fields that carries text, prefixed for a message.
fn error_detail(json: Option<&JsonValue>) -> String {
    for key in ["error_description", "detail", "message", "error"] {
        if let Some(value) = json
            .and_then(|json| json.get(key))
            .and_then(JsonValue::as_str)
            .map(crate::js::trim)
            .filter(|value| !value.is_empty())
        {
            return format!(": {value}");
        }
    }
    String::new()
}

/// `pollForIdentityToken`'s `poll`: one token request mapped to a poll result.
struct IdentityTokenPoll<'a> {
    context: &'a OAuthContext,
    device: &'a DeviceAuthorization,
}

#[async_trait]
impl DeviceCodePoll<String> for IdentityTokenPoll<'_> {
    async fn poll(&self) -> DeviceCodePollResult<String> {
        // The mint request's bearer token is added by the flow, not here; the poll carries the
        // device code and client id only.
        let response = match send(
            self.context,
            "POST",
            DEVICE_TOKEN_URL,
            FORM_HEADERS,
            form_body(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", &self.device.device_code),
                ("client_id", CLIENT_ID),
            ]),
            Some(REQUEST_TIMEOUT_MS),
        )
        .await
        {
            Ok(response) => response,
            Err(error) => {
                return DeviceCodePollResult::Failed {
                    message: error.message,
                };
            }
        };
        let json = response.json();
        let access_token = json
            .as_ref()
            .and_then(|json| json.get("access_token"))
            .and_then(JsonValue::as_str)
            .filter(|value| !value.is_empty());
        if response.is_ok()
            && let Some(access_token) = access_token
        {
            return DeviceCodePollResult::Complete(access_token.to_string());
        }
        match json
            .as_ref()
            .and_then(|json| json.get("error"))
            .and_then(JsonValue::as_str)
        {
            Some("authorization_pending") => DeviceCodePollResult::Pending,
            Some("slow_down") => DeviceCodePollResult::SlowDown {
                interval_seconds: positive_number(
                    json.as_ref().and_then(|json| json.get("interval")),
                ),
            },
            Some("access_denied") => DeviceCodePollResult::Failed {
                message: "Meta login was denied.".to_string(),
            },
            Some("expired_token") => DeviceCodePollResult::Failed {
                message: "Meta device authorization expired. Please restart login.".to_string(),
            },
            _ => DeviceCodePollResult::Failed {
                message: format!(
                    "Meta device token request failed with status {}{}",
                    response.status,
                    error_detail(json.as_ref())
                ),
            },
        }
    }
}
