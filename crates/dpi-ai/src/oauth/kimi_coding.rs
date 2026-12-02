// The Kimi Code (subscription) OAuth flow: `packages/ai/src/auth/oauth/kimi-coding.ts`.
//
// An RFC 8628 device authorization grant with JSON responses against `auth.kimi.com`, whose host can
// be overridden (`KIMI_CODE_OAUTH_HOST`, then `KIMI_OAUTH_HOST`). The access token is a bearer token
// for `api.kimi.com/coding`.
//
// Two rules beyond the grant: a device authorization that omits `interval`/`expires_in` gets the
// flow's own defaults (5 seconds, 15 minutes) rather than the poller's, and the refresh retries a 429
// or a 5xx three times with doubling delays while treating `401`/`403`/`invalid_grant` as final -
// those mean the stored credential is dead and `Models` clears it.

use async_trait::async_trait;
use dpi_ai_core::Extra;
use dpi_ai_core::json::JsonValue;

use crate::auth::{
    AuthEvent, AuthInteraction, LoginOptions, ModelAuth, ModelsError, OAuthAuth, OAuthToken, Signal,
};
use crate::oauth::device_code::{
    DeviceCodePoll, DeviceCodePollOptions, DeviceCodePollResult, abortable_sleep,
    poll_oauth_device_code_flow,
};
use crate::oauth::runtime::{OAuthContext, form_body, oauth_error, positive_number, send};
use crate::oauth::trusted_url::trusted_http_url;

const CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
const DEFAULT_OAUTH_HOST: &str = "https://auth.kimi.com";
const DEVICE_CODE_TIMEOUT_SECONDS: f64 = 15.0 * 60.0;
const DEFAULT_POLL_INTERVAL_SECONDS: f64 = 5.0;
const REQUEST_TIMEOUT_MS: u64 = 30_000;
const REFRESH_MAX_RETRIES: u32 = 3;

/// `kimiCodingOAuth`: the Kimi Code flow, over one [`OAuthContext`].
#[derive(Clone)]
pub struct KimiCodingOAuth {
    context: OAuthContext,
}

impl KimiCodingOAuth {
    /// The flow over `context`.
    #[must_use]
    pub fn new(context: OAuthContext) -> Self {
        Self { context }
    }

    /// `getOauthHost`: the override, with trailing slashes removed, or the default host.
    fn oauth_host(&self) -> String {
        let override_host = self
            .context
            .env_value("KIMI_CODE_OAUTH_HOST")
            .or_else(|| self.context.env_value("KIMI_OAUTH_HOST"));
        let host = override_host.unwrap_or_else(|| DEFAULT_OAUTH_HOST.to_string());
        host.trim_end_matches('/').to_string()
    }
}

/// `DeviceAuthorization`: the device grant with the flow's defaults applied.
struct DeviceAuthorization {
    device_code: String,
    user_code: String,
    /// `verification_uri_complete` is what the flow shows; both are validated as trusted URLs.
    verification_uri_complete: String,
    interval_seconds: f64,
    expires_in_seconds: f64,
}

#[async_trait]
impl OAuthAuth for KimiCodingOAuth {
    fn name(&self) -> &str {
        "Kimi Code (subscription)"
    }

    fn is_subscription(&self) -> bool {
        true
    }

    fn login_label(&self) -> Option<&str> {
        Some("Sign in with Kimi Code")
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        _options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        let oauth_host = self.oauth_host();
        let device = self.start_device_authorization(&oauth_host).await?;
        interaction.notify(AuthEvent::DeviceCode {
            user_code: device.user_code.clone(),
            verification_uri: device.verification_uri_complete.clone(),
            open_browser_on_confirm: None,
            copy_code_on_confirm: None,
            interval_seconds: Some(dpi_ai_core::JsNumber::new(device.interval_seconds)),
            expires_in_seconds: Some(dpi_ai_core::JsNumber::new(device.expires_in_seconds)),
        });
        self.poll_for_token(&oauth_host, &device).await
    }

    async fn refresh(
        &self,
        token: &OAuthToken,
        signal: &Signal,
    ) -> Result<OAuthToken, ModelsError> {
        signal.check()?;
        let oauth_host = self.oauth_host();
        let mut last_error: Option<ModelsError> = None;
        for attempt in 0..=REFRESH_MAX_RETRIES {
            if attempt > 0 {
                // `sleep(1000 * 2 ** (attempt - 1), signal)`: a cancelled wait rejects.
                let delay = 1000.0 * 2f64.powi(i32::try_from(attempt - 1).unwrap_or(0));
                abortable_sleep(&self.context, delay).await?;
            }
            if self.context.is_cancelled() || signal.is_cancelled() {
                return Err(oauth_error("Kimi Code token refresh aborted"));
            }
            let response = match send(
                &self.context,
                "POST",
                &format!("{oauth_host}/api/oauth/token"),
                FORM_HEADERS,
                form_body(&[
                    ("client_id", CLIENT_ID),
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &token.refresh),
                ]),
                Some(REQUEST_TIMEOUT_MS),
            )
            .await
            {
                Ok(response) => response,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            let json = response.json().unwrap_or(JsonValue::Null);
            if response.is_ok() {
                return parse_token_response(&json, "refresh", self.context.clock.now_ms());
            }
            let description = json
                .get("error_description")
                .and_then(JsonValue::as_str)
                .map_or_else(String::new, |description| format!(": {description}"));
            if response.status == 401
                || response.status == 403
                || json.get("error").and_then(JsonValue::as_str) == Some("invalid_grant")
            {
                return Err(oauth_error(format!(
                    "Kimi Code token refresh unauthorized (status {}){description}",
                    response.status
                )));
            }
            if (response.status == 429 || response.status >= 500) && attempt < REFRESH_MAX_RETRIES {
                last_error = Some(oauth_error(format!(
                    "Kimi Code token refresh failed with status {}",
                    response.status
                )));
                continue;
            }
            let text = json.to_json_text();
            let suffix = if text.is_empty() {
                String::new()
            } else {
                format!(": {text}")
            };
            return Err(oauth_error(format!(
                "Kimi Code token refresh failed with status {}{suffix}",
                response.status
            )));
        }
        Err(last_error.unwrap_or_else(|| oauth_error("Kimi Code token refresh failed")))
    }

    async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
        let mut headers = dpi_ai_core::ProviderHeaders::default();
        headers.insert("Authorization", Some(format!("Bearer {}", token.access)));
        Ok(ModelAuth {
            headers: Some(headers),
            ..ModelAuth::default()
        })
    }
}

impl KimiCodingOAuth {
    /// `startDeviceAuthorization`: the form request, with the flow's own defaults.
    async fn start_device_authorization(
        &self,
        oauth_host: &str,
    ) -> Result<DeviceAuthorization, ModelsError> {
        let response = send(
            &self.context,
            "POST",
            &format!("{oauth_host}/api/oauth/device_authorization"),
            FORM_HEADERS,
            form_body(&[("client_id", CLIENT_ID)]),
            Some(REQUEST_TIMEOUT_MS),
        )
        .await?;
        if !response.is_ok() {
            let suffix = if response.body.is_empty() {
                String::new()
            } else {
                format!(": {}", response.body)
            };
            return Err(oauth_error(format!(
                "Kimi Code device authorization failed with status {}{suffix}",
                response.status
            )));
        }
        let json = response.json().unwrap_or(JsonValue::Null);
        let device_code = json.get("device_code").and_then(JsonValue::as_str);
        let user_code = json.get("user_code").and_then(JsonValue::as_str);
        let verification_uri = json
            .get("verification_uri")
            .and_then(JsonValue::as_str)
            .and_then(trusted_http_url);
        let verification_uri_complete = json
            .get("verification_uri_complete")
            .and_then(JsonValue::as_str)
            .and_then(trusted_http_url);
        let (Some(device_code), Some(user_code), Some(_), Some(complete)) = (
            device_code,
            user_code,
            verification_uri,
            verification_uri_complete,
        ) else {
            return Err(oauth_error(format!(
                "Invalid Kimi Code device authorization response: {}",
                json.to_json_text()
            )));
        };
        Ok(DeviceAuthorization {
            device_code: device_code.to_string(),
            user_code: user_code.to_string(),
            verification_uri_complete: complete,
            interval_seconds: positive_number(json.get("interval"))
                .unwrap_or(DEFAULT_POLL_INTERVAL_SECONDS),
            expires_in_seconds: positive_number(json.get("expires_in"))
                .unwrap_or(DEVICE_CODE_TIMEOUT_SECONDS),
        })
    }

    /// `pollForToken`: the device grant's poll loop, which yields the token pair.
    async fn poll_for_token(
        &self,
        oauth_host: &str,
        device: &DeviceAuthorization,
    ) -> Result<OAuthToken, ModelsError> {
        let poll = TokenPoll {
            context: &self.context,
            token_url: format!("{oauth_host}/api/oauth/token"),
            device,
        };
        poll_oauth_device_code_flow(
            DeviceCodePollOptions {
                interval_seconds: Some(device.interval_seconds),
                expires_in_seconds: Some(device.expires_in_seconds),
                wait_before_first_poll: true,
            },
            &poll,
            &self.context,
            &Signal::default(),
        )
        .await
    }
}

/// The two headers every Kimi Code request carries.
const FORM_HEADERS: &[(&str, &str)] = &[
    ("Content-Type", "application/x-www-form-urlencoded"),
    ("Accept", "application/json"),
];

/// `parseTokenResponse`: the three required fields and the expiry.
fn parse_token_response(
    json: &JsonValue,
    operation: &str,
    now_ms: f64,
) -> Result<OAuthToken, ModelsError> {
    let access = json
        .get("access_token")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty());
    let refresh = json
        .get("refresh_token")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty());
    let expires_in = positive_number(json.get("expires_in"));
    let (Some(access), Some(refresh), Some(expires_in)) = (access, refresh, expires_in) else {
        return Err(oauth_error(format!(
            "Kimi Code token {operation} response missing fields: {}",
            json.to_json_text()
        )));
    };
    Ok(OAuthToken {
        access: access.to_string(),
        refresh: refresh.to_string(),
        expires: dpi_ai_core::JsNumber::new(now_ms + expires_in * 1000.0),
        extra: Extra::new(),
    })
}

/// `pollForToken`'s `poll`: one token request mapped to a poll result.
struct TokenPoll<'a> {
    context: &'a OAuthContext,
    token_url: String,
    device: &'a DeviceAuthorization,
}

#[async_trait]
impl DeviceCodePoll<OAuthToken> for TokenPoll<'_> {
    async fn poll(&self) -> DeviceCodePollResult<OAuthToken> {
        let response = match send(
            self.context,
            "POST",
            &self.token_url,
            FORM_HEADERS,
            form_body(&[
                ("client_id", CLIENT_ID),
                ("device_code", &self.device.device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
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
        if response.status >= 500 {
            let suffix = if response.body.is_empty() {
                String::new()
            } else {
                format!(": {}", response.body)
            };
            return DeviceCodePollResult::Failed {
                message: format!(
                    "Kimi Code device token request failed with status {}{suffix}",
                    response.status
                ),
            };
        }
        let json = response.json().unwrap_or(JsonValue::Null);
        if response.is_ok()
            && json
                .get("access_token")
                .and_then(JsonValue::as_str)
                .is_some()
        {
            return match parse_token_response(&json, "poll", self.context.clock.now_ms()) {
                Ok(token) => DeviceCodePollResult::Complete(token),
                Err(error) => DeviceCodePollResult::Failed {
                    message: error.message,
                },
            };
        }
        let error = json.get("error").and_then(JsonValue::as_str);
        let description = json
            .get("error_description")
            .and_then(JsonValue::as_str)
            .map_or_else(String::new, |description| format!(": {description}"));
        match error {
            Some("authorization_pending") => DeviceCodePollResult::Pending,
            Some("slow_down") => DeviceCodePollResult::SlowDown {
                interval_seconds: positive_number(json.get("interval")),
            },
            Some("expired_token") => DeviceCodePollResult::Failed {
                message: "Kimi Code device authorization expired. Please restart login."
                    .to_string(),
            },
            Some("access_denied") => DeviceCodePollResult::Failed {
                message: "Kimi Code login was denied.".to_string(),
            },
            other => {
                let detail =
                    other.map_or_else(String::new, |error| format!(": {error}{description}"));
                DeviceCodePollResult::Failed {
                    message: format!(
                        "Kimi Code device token request failed (status {}){detail}",
                        response.status
                    ),
                }
            }
        }
    }
}
