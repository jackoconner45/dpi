// The xAI OAuth device-code flow: `packages/ai/src/auth/oauth/xai.ts`.
//
// An RFC 8628 device authorization grant against `auth.x.ai`, with three rules of its own:
//
//   1. The verification URI is opened in the user's browser, so it must be an `https:` URL: a
//      malicious response must not be able to make the host launch something else.
//   2. `interval: 0` is legal (RFC 8628 means "no minimum wait"), so a non-positive interval falls
//      back to the poller's default instead of failing the login, and `expires_in` must be positive.
//   3. xAI may omit `refresh_token` on a refresh when the token is not rotated, so the stored one is
//      kept; a refresh that omits `expires_in` assumes one hour.

use async_trait::async_trait;
use dpi_ai_core::Extra;
use dpi_ai_core::json::JsonValue;

use crate::auth::{
    AuthEvent, AuthInteraction, LoginOptions, ModelAuth, ModelsError, OAuthAuth, OAuthToken, Signal,
};
use crate::oauth::device_code::{
    DeviceCodePoll, DeviceCodePollOptions, DeviceCodePollResult, poll_oauth_device_code_flow,
};
use crate::oauth::runtime::{OAuthContext, form_body, oauth_error, send};

const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const XAI_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const XAI_DEVICE_CODE_URL: &str = "https://auth.x.ai/oauth2/device/code";
const XAI_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
/// Refresh slightly before the reported expiry so a token does not die mid-request.
const REFRESH_SKEW_MS: f64 = 5.0 * 60.0 * 1000.0;
const DEFAULT_TOKEN_LIFETIME_SECONDS: f64 = 3600.0;

/// `xaiOAuth`: the xAI flow, over one [`OAuthContext`].
#[derive(Clone)]
pub struct XaiOAuth {
    context: OAuthContext,
}

impl XaiOAuth {
    /// The flow over `context`.
    #[must_use]
    pub fn new(context: OAuthContext) -> Self {
        Self { context }
    }
}

/// `OAuthHttpResponse`: a response the flow branches on, with its parsed body.
struct OAuthHttpResponse {
    ok: bool,
    status: u16,
    body: JsonValue,
}

/// `XaiDeviceCode`: the device grant's fields.
struct XaiDeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    interval_seconds: Option<f64>,
    expires_in_seconds: f64,
}

#[async_trait]
impl OAuthAuth for XaiOAuth {
    fn name(&self) -> &str {
        "xAI (Grok/X subscription)"
    }

    fn is_subscription(&self) -> bool {
        true
    }

    fn login_label(&self) -> Option<&str> {
        Some("Sign in with SuperGrok or X Premium")
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        _options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        let device = self.request_device_code().await?;
        interaction.notify(AuthEvent::DeviceCode {
            user_code: device.user_code.clone(),
            verification_uri: device
                .verification_uri_complete
                .clone()
                .unwrap_or_else(|| device.verification_uri.clone()),
            open_browser_on_confirm: None,
            copy_code_on_confirm: None,
            interval_seconds: device.interval_seconds.map(dpi_ai_core::JsNumber::new),
            expires_in_seconds: Some(dpi_ai_core::JsNumber::new(device.expires_in_seconds)),
        });
        let poll = TokenPoll {
            context: &self.context,
            device: &device,
        };
        poll_oauth_device_code_flow(
            DeviceCodePollOptions {
                interval_seconds: device.interval_seconds,
                expires_in_seconds: Some(device.expires_in_seconds),
                wait_before_first_poll: true,
            },
            &poll,
            &self.context,
            &Signal::default(),
        )
        .await
    }

    async fn refresh(
        &self,
        token: &OAuthToken,
        signal: &Signal,
    ) -> Result<OAuthToken, ModelsError> {
        signal.check()?;
        let response = post_form_at(
            &self.context,
            XAI_TOKEN_URL,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", XAI_CLIENT_ID),
                ("refresh_token", &token.refresh),
            ],
        )
        .await?;
        if !response.ok {
            return Err(request_failure("token refresh", &response));
        }
        self.credentials_from_token_response(&response.body, Some(&token.refresh))
    }

    async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
        Ok(ModelAuth {
            api_key: Some(token.access.clone()),
            ..ModelAuth::default()
        })
    }
}

impl XaiOAuth {
    /// `requestDeviceCode`: the device-code form request and its field validation.
    async fn request_device_code(&self) -> Result<XaiDeviceCode, ModelsError> {
        let response = post_form_at(
            &self.context,
            XAI_DEVICE_CODE_URL,
            &[
                ("client_id", XAI_CLIENT_ID),
                ("scope", XAI_SCOPE),
                ("referrer", "dpi"),
            ],
        )
        .await?;
        if !response.ok {
            return Err(request_failure("device authorization", &response));
        }
        parse_device_code(&response.body)
    }

    /// `credentialsFromTokenResponse`: the access token, the kept refresh token, and the expiry.
    ///
    /// # Errors
    ///
    /// Returns `Invalid xAI OAuth response field: <name>` for a required field that is missing or
    /// malformed, which is the original's `requiredString`/`positiveNumber` refusal.
    fn credentials_from_token_response(
        &self,
        body: &JsonValue,
        previous_refresh_token: Option<&str>,
    ) -> Result<OAuthToken, ModelsError> {
        let access = required_string(body, "access_token")?;
        // xAI may omit `refresh_token` on a refresh when the token is not rotated.
        let refresh = match body.get("refresh_token") {
            None | Some(JsonValue::Null) => match previous_refresh_token {
                Some(previous) => previous.to_string(),
                None => required_string(body, "refresh_token")?,
            },
            Some(_) => required_string(body, "refresh_token")?,
        };
        let expires_in_seconds = match body.get("expires_in") {
            None | Some(JsonValue::Null) => DEFAULT_TOKEN_LIFETIME_SECONDS,
            Some(_) => positive_number(body, "expires_in")?,
        };
        Ok(OAuthToken {
            access,
            refresh,
            expires: dpi_ai_core::JsNumber::new(
                self.context.clock.now_ms() + expires_in_seconds * 1000.0 - REFRESH_SKEW_MS,
            ),
            extra: Extra::new(),
        })
    }
}

/// The two headers every xAI request carries.
const FORM_HEADERS: &[(&str, &str)] = &[
    ("Accept", "application/json"),
    ("Content-Type", "application/x-www-form-urlencoded"),
];

/// `requiredString`: a non-empty string field, or the message naming it.
fn required_string(body: &JsonValue, field: &str) -> Result<String, ModelsError> {
    body.get(field)
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| oauth_error(format!("Invalid xAI OAuth response field: {field}")))
}

/// `positiveNumber`: a finite number above zero, or the message naming it.
fn positive_number(body: &JsonValue, field: &str) -> Result<f64, ModelsError> {
    body.get(field)
        .and_then(JsonValue::as_number)
        .map(dpi_ai_core::JsNumber::get)
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or_else(|| oauth_error(format!("Invalid xAI OAuth response field: {field}")))
}

/// `validateVerificationUri`: an `https:` URL, or the untrusted-URI refusal.
fn validate_verification_uri(raw: &str) -> Result<String, ModelsError> {
    let url = url::Url::parse(raw)
        .map_err(|_| oauth_error("Untrusted verification URI in xAI OAuth response"))?;
    if url.scheme() != "https" {
        return Err(oauth_error(
            "Untrusted verification URI in xAI OAuth response",
        ));
    }
    Ok(url.as_str().to_string())
}

/// `parseDeviceCode`: the three required fields, the two optional ones, and the URI checks.
fn parse_device_code(body: &JsonValue) -> Result<XaiDeviceCode, ModelsError> {
    // RFC 8628 allows interval 0 (no minimum wait); fall back to the poller's default instead of
    // failing on non-positive or malformed values.
    let interval_seconds = body
        .get("interval")
        .and_then(JsonValue::as_number)
        .map(dpi_ai_core::JsNumber::get)
        .filter(|value| value.is_finite() && *value > 0.0);
    let verification_uri_complete = body
        .get("verification_uri_complete")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .map(validate_verification_uri)
        .transpose()?;
    let device_code = required_string(body, "device_code")?;
    let user_code = required_string(body, "user_code")?;
    let verification_uri = validate_verification_uri(&required_string(body, "verification_uri")?)?;
    let expires_in_seconds = positive_number(body, "expires_in")?;
    Ok(XaiDeviceCode {
        device_code,
        user_code,
        verification_uri,
        verification_uri_complete,
        interval_seconds,
        expires_in_seconds,
    })
}

/// `requestFailure`: the upstream error code and description, when the body carries them.
fn request_failure(action: &str, response: &OAuthHttpResponse) -> ModelsError {
    let error = response.body.get("error").and_then(JsonValue::as_str);
    let description = response
        .body
        .get("error_description")
        .and_then(JsonValue::as_str);
    let detail = [error, description]
        .into_iter()
        .flatten()
        .collect::<Vec<&str>>()
        .join(": ");
    let suffix = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    oauth_error(format!(
        "xAI OAuth {action} failed (HTTP {}){suffix}",
        response.status
    ))
}

/// `pollForTokens`'s `poll`: one token request mapped to a poll result.
struct TokenPoll<'a> {
    context: &'a OAuthContext,
    device: &'a XaiDeviceCode,
}

#[async_trait]
impl DeviceCodePoll<OAuthToken> for TokenPoll<'_> {
    async fn poll(&self) -> DeviceCodePollResult<OAuthToken> {
        let response = match post_form_at(
            self.context,
            XAI_TOKEN_URL,
            &[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", XAI_CLIENT_ID),
                ("device_code", &self.device.device_code),
            ],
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
        if response.ok {
            let flow = XaiOAuth {
                context: self.context.clone(),
            };
            return match flow.credentials_from_token_response(&response.body, None) {
                Ok(token) => DeviceCodePollResult::Complete(token),
                Err(error) => DeviceCodePollResult::Failed {
                    message: error.message,
                },
            };
        }
        let error = response.body.get("error").and_then(JsonValue::as_str);
        match error {
            Some("authorization_pending") => DeviceCodePollResult::Pending,
            Some("slow_down") => DeviceCodePollResult::SlowDown {
                interval_seconds: response
                    .body
                    .get("interval")
                    .and_then(JsonValue::as_number)
                    .map(dpi_ai_core::JsNumber::get),
            },
            Some("access_denied" | "authorization_denied") => DeviceCodePollResult::Failed {
                message: "xAI device authorization was denied".to_string(),
            },
            Some("expired_token") => DeviceCodePollResult::Failed {
                message: "xAI device code expired".to_string(),
            },
            _ => DeviceCodePollResult::Failed {
                message: request_failure("device token polling", &response).message,
            },
        }
    }
}

/// `postForm` at a chosen URL, which is all the two endpoints differ by.
async fn post_form_at(
    context: &OAuthContext,
    url: &str,
    fields: &[(&str, &str)],
) -> Result<OAuthHttpResponse, ModelsError> {
    let response = send(context, "POST", url, FORM_HEADERS, form_body(fields), None)
        .await
        .map_err(|error| {
            if context.is_cancelled() {
                oauth_error(crate::oauth::runtime::LOGIN_CANCELLED)
            } else {
                error
            }
        })?;
    // An unparseable body is only fatal when the request itself succeeded, as the original has it.
    let body = match response.json() {
        Some(json @ JsonValue::Object(_)) => json,
        _ if response.is_ok() => {
            return Err(oauth_error(format!(
                "xAI OAuth returned invalid JSON (HTTP {})",
                response.status
            )));
        }
        _ => JsonValue::Null,
    };
    Ok(OAuthHttpResponse {
        ok: response.is_ok(),
        status: response.status,
        body,
    })
}
