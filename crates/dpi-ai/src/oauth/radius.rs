// The Radius gateway OAuth flow: `packages/ai/src/auth/oauth/radius.ts`.
//
// Radius is a pi-messages gateway. Its OAuth client APIs live on the configured gateway, so only the
// interactive browser authorization endpoint is discovered (`GET /v1/oauth`); the token endpoint
// (`/v1/oauth/token`) and the device endpoint (`/v1/oauth/device`) are used directly.
//
// Two login methods: a browser callback on the fixed port 1456, and a device-code grant. The browser
// method exchanges the code inside the callback handler, so a failed exchange is reported on the page
// before the login reports it.

use std::sync::Arc;

use async_trait::async_trait;
use dpi_ai_core::Extra;
use dpi_ai_core::json::JsonValue;

use crate::auth::{
    AuthEvent, AuthInteraction, AuthPrompt, AuthSelectOption, LoginOptions, ModelAuth, ModelsError,
    OAuthAuth, OAuthToken, Signal,
};
use crate::oauth::callback_server::{OAuthCallbackServerOptions, start_oauth_callback_server};
use crate::oauth::device_code::{
    DeviceCodePoll, DeviceCodePollOptions, DeviceCodePollResult, poll_oauth_device_code_flow,
};
use crate::oauth::pkce::generate_pkce;
use crate::oauth::runtime::{
    LOGIN_CANCELLED, OAuthContext, OAuthResponse, form_body, oauth_error, send, with_query,
};
use crate::oauth::trusted_url::trusted_http_url;

const CALLBACK_HOST: &str = "127.0.0.1";
const CALLBACK_PORT: u16 = 1456;
const CALLBACK_PATH: &str = "/oauth/callback";
const REDIRECT_URI: &str = "http://127.0.0.1:1456/oauth/callback";
const TOKEN_EXPIRY_SKEW_MS: f64 = 60_000.0;
const LOGIN_METHOD_BROWSER: &str = "browser";
const LOGIN_METHOD_DEVICE_CODE: &str = "device-code";
const OAUTH_CLIENT_ID: &str = "pi-gateway";
const OAUTH_SCOPE: &str = "gateway offline_access";
const OAUTH_DEVICE_CODE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// `createRadiusOAuth`: a gateway-backed flow, named for the provider it serves.
#[derive(Clone)]
pub struct RadiusOAuth {
    name: String,
    gateway: String,
    context: OAuthContext,
}

impl RadiusOAuth {
    /// The flow for `name` against `gateway`, normalized to an absolute base URL.
    #[must_use]
    pub fn new(context: OAuthContext, name: impl Into<String>, gateway: &str) -> Self {
        Self {
            name: name.into(),
            gateway: normalize_gateway_url(gateway),
            context,
        }
    }

    /// `normalizeRadiusGatewayUrl`: an `http(s)` scheme and no trailing slash.
    ///
    /// The original reads it from `providers/radius-config.ts`; the function is two lines and this
    /// slice does not own that module, so it lives here.
    #[must_use]
    pub fn gateway(&self) -> &str {
        &self.gateway
    }
}

/// `normalizeRadiusGatewayUrl`: `https://` when there is no scheme, and no trailing slashes.
fn normalize_gateway_url(value: &str) -> String {
    let with_scheme = if value.starts_with("http://") || value.starts_with("https://") {
        value.to_string()
    } else {
        format!("https://{value}")
    };
    with_scheme.trim_end_matches('/').to_string()
}

/// `RadiusOAuthDiscovery`: the one endpoint the gateway advertises.
struct RadiusOAuthDiscovery {
    authorization_endpoint: String,
}

/// `DeviceAuthorizationResponse`: the device grant's fields.
struct DeviceAuthorizationResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: f64,
    interval: Option<f64>,
}

#[async_trait]
impl OAuthAuth for RadiusOAuth {
    fn name(&self) -> &str {
        &self.name
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        _options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        let login_method = interaction
            .prompt(&AuthPrompt::Select {
                message: format!("Sign in to {}:", self.name),
                options: vec![
                    AuthSelectOption {
                        id: LOGIN_METHOD_BROWSER.to_string(),
                        label: "Sign in with browser (recommended)".to_string(),
                        description: None,
                    },
                    AuthSelectOption {
                        id: LOGIN_METHOD_DEVICE_CODE.to_string(),
                        label: "Sign in with device code (when signing in from another device)"
                            .to_string(),
                        description: None,
                    },
                ],
            })
            .await?;
        match login_method.as_str() {
            LOGIN_METHOD_DEVICE_CODE => self.login_with_device_code(interaction).await,
            LOGIN_METHOD_BROWSER => {
                let discovery = self.load_discovery().await?;
                self.login_with_browser(&discovery.authorization_endpoint, interaction)
                    .await
            }
            other => Err(oauth_error(format!(
                "Unknown {} sign-in method: {other}",
                self.name
            ))),
        }
    }

    async fn refresh(
        &self,
        token: &OAuthToken,
        signal: &Signal,
    ) -> Result<OAuthToken, ModelsError> {
        signal.check()?;
        self.request_oauth_token(&form_body(&[
            ("grant_type", "refresh_token"),
            ("client_id", OAUTH_CLIENT_ID),
            ("refresh_token", &token.refresh),
        ]))
        .await
    }

    async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
        Ok(ModelAuth {
            api_key: Some(token.access.clone()),
            ..ModelAuth::default()
        })
    }
}

impl RadiusOAuth {
    /// `loadRadiusOAuthDiscovery`: the gateway's authorization endpoint.
    async fn load_discovery(&self) -> Result<RadiusOAuthDiscovery, ModelsError> {
        let response = send(
            &self.context,
            "GET",
            &format!("{}/v1/oauth", self.gateway),
            &[("accept", "application/json")],
            String::new(),
            None,
        )
        .await?;
        if !response.is_ok() {
            return Err(oauth_error(format!(
                "Could not load Radius OAuth config from {}: {} {}",
                self.gateway, response.status, response.body
            )));
        }
        let json = response.json().unwrap_or(JsonValue::Null);
        let authorization_endpoint = json
            .get("authorizationEndpoint")
            .and_then(JsonValue::as_str)
            .and_then(trusted_http_url);
        let Some(authorization_endpoint) = authorization_endpoint else {
            return Err(oauth_error(format!(
                "Invalid Radius OAuth config from {}",
                self.gateway
            )));
        };
        Ok(RadiusOAuthDiscovery {
            authorization_endpoint,
        })
    }

    /// `requestOAuthToken`: one form request against the gateway's token endpoint.
    async fn request_oauth_token(&self, body: &str) -> Result<OAuthToken, ModelsError> {
        let response = match send(
            &self.context,
            "POST",
            &format!("{}/v1/oauth/token", self.gateway),
            &[
                ("accept", "application/json"),
                ("content-type", "application/x-www-form-urlencoded"),
            ],
            body.to_string(),
            None,
        )
        .await
        {
            Ok(response) => response,
            Err(error) if self.context.is_cancelled() => {
                let _ = error;
                return Err(oauth_error(LOGIN_CANCELLED));
            }
            Err(error) => return Err(error),
        };
        if !response.is_ok() {
            return Err(read_oauth_response_error(
                &response,
                "Radius OAuth token request failed",
            ));
        }
        Ok(credential_from_token_response(&self.context, &response))
    }

    /// `loginWithBrowser`: discover, authorize, and exchange the code inside the callback.
    async fn login_with_browser(
        &self,
        authorization_endpoint: &str,
        interaction: &dyn AuthInteraction,
    ) -> Result<OAuthToken, ModelsError> {
        let pkce = generate_pkce(self.context.random.as_ref());
        let state = self.context.random.uuid_v4();
        let authorize_url = with_query(
            authorization_endpoint,
            &[
                ("response_type", "code"),
                ("client_id", OAUTH_CLIENT_ID),
                ("redirect_uri", REDIRECT_URI),
                ("scope", OAUTH_SCOPE),
                ("code_challenge", &pkce.challenge),
                ("code_challenge_method", "S256"),
                ("handoff", "url"),
                ("state", &state),
            ],
        );
        let context = self.context.clone();
        let gateway = self.gateway.clone();
        let verifier = pkce.verifier.clone();
        let callback = start_oauth_callback_server(
            OAuthCallbackServerOptions {
                provider_name: "Radius".to_string(),
                host: CALLBACK_HOST.to_string(),
                port: CALLBACK_PORT,
                path: CALLBACK_PATH.to_string(),
                redirect_host: None,
                state: Some(state),
                complete: Arc::new(move |code: String| {
                    let flow = RadiusOAuth {
                        name: String::new(),
                        gateway: gateway.clone(),
                        context: context.clone(),
                    };
                    let verifier = verifier.clone();
                    Box::pin(async move {
                        flow.request_oauth_token(&form_body(&[
                            ("grant_type", "authorization_code"),
                            ("client_id", OAUTH_CLIENT_ID),
                            ("redirect_uri", REDIRECT_URI),
                            ("code", &code),
                            ("code_verifier", &verifier),
                        ]))
                        .await
                    })
                }),
                timeout_ms: None,
            },
            &self.context,
        )
        .await
        .map_err(|error| oauth_error(error.to_string()))?;
        interaction.notify(AuthEvent::Progress {
            message: format!("Listening for OAuth callback on {REDIRECT_URI}"),
        });
        interaction.notify(AuthEvent::AuthUrl {
            url: authorize_url,
            instructions: Some("Continue in your browser.".to_string()),
        });
        let result = callback.wait(self.context.cancel.as_ref()).await;
        callback.close();
        let credential = result?;
        credential.ok_or_else(|| oauth_error("OAuth callback did not complete."))
    }

    /// `requestDeviceAuthorization`: the device grant's form request.
    async fn request_device_authorization(
        &self,
    ) -> Result<DeviceAuthorizationResponse, ModelsError> {
        let response = match send(
            &self.context,
            "POST",
            &format!("{}/v1/oauth/device", self.gateway),
            &[
                ("accept", "application/json"),
                ("content-type", "application/x-www-form-urlencoded"),
            ],
            form_body(&[("client_id", OAUTH_CLIENT_ID), ("scope", OAUTH_SCOPE)]),
            None,
        )
        .await
        {
            Ok(response) => response,
            Err(error) if self.context.is_cancelled() => {
                let _ = error;
                return Err(oauth_error(LOGIN_CANCELLED));
            }
            Err(error) => return Err(error),
        };
        if !response.is_ok() {
            return Err(read_oauth_response_error(
                &response,
                "Radius OAuth device authorization failed",
            ));
        }
        let json = response.json().unwrap_or(JsonValue::Null);
        let field = |name: &str| {
            json.get(name)
                .and_then(JsonValue::as_str)
                .filter(|value| !value.is_empty())
        };
        let (Some(device_code), Some(user_code), Some(verification_uri)) = (
            field("device_code"),
            field("user_code"),
            field("verification_uri"),
        ) else {
            return Err(oauth_error(
                "Radius OAuth device authorization response is missing required fields",
            ));
        };
        let Some(expires_in) = json
            .get("expires_in")
            .and_then(JsonValue::as_number)
            .filter(|expires_in| expires_in.get() != 0.0)
        else {
            return Err(oauth_error(
                "Radius OAuth device authorization response is missing required fields",
            ));
        };
        let Some(verification_uri) = trusted_http_url(verification_uri) else {
            return Err(oauth_error(
                "Untrusted verification_uri in Radius OAuth device authorization response",
            ));
        };
        Ok(DeviceAuthorizationResponse {
            device_code: device_code.to_string(),
            user_code: user_code.to_string(),
            verification_uri,
            expires_in: expires_in.get(),
            interval: json
                .get("interval")
                .and_then(JsonValue::as_number)
                .map(dpi_ai_core::JsNumber::get),
        })
    }

    /// `loginWithDeviceCode`: the device grant, whose poll branches on the gateway's OAuth error.
    async fn login_with_device_code(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<OAuthToken, ModelsError> {
        let device = self.request_device_authorization().await?;
        interaction.notify(AuthEvent::DeviceCode {
            user_code: device.user_code.clone(),
            verification_uri: device.verification_uri.clone(),
            open_browser_on_confirm: None,
            copy_code_on_confirm: None,
            interval_seconds: device.interval.map(dpi_ai_core::JsNumber::new),
            expires_in_seconds: Some(dpi_ai_core::JsNumber::new(device.expires_in)),
        });
        let poll = DevicePoll {
            context: &self.context,
            gateway: &self.gateway,
            device_code: &device.device_code,
        };
        poll_oauth_device_code_flow(
            DeviceCodePollOptions {
                interval_seconds: device.interval,
                expires_in_seconds: Some(device.expires_in),
                wait_before_first_poll: false,
            },
            &poll,
            &self.context,
            &Signal::default(),
        )
        .await
    }
}

/// `readOAuthResponseError`: the gateway's error body as a message.
fn read_oauth_response_error(response: &OAuthResponse, message: &str) -> ModelsError {
    let text = response.body.clone();
    let mut oauth_error_value = None;
    let mut description = None;
    if !text.is_empty() {
        match JsonValue::parse(&text) {
            Ok(json) => {
                oauth_error_value = json
                    .get("error")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string);
                description = json
                    .get("error_description")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string);
            }
            Err(_) => description = Some(text),
        }
    }
    let detail = match (&oauth_error_value, &description) {
        (Some(error), Some(description)) => format!("{error}: {description}"),
        (Some(error), None) => error.clone(),
        (None, Some(description)) => description.clone(),
        (None, None) => response.status.to_string(),
    };
    oauth_error(format!("{message}: {detail}"))
}

/// `loginWithDeviceCode`'s `poll`: the gateway's token request, mapped to a poll result.
struct DevicePoll<'a> {
    context: &'a OAuthContext,
    gateway: &'a str,
    device_code: &'a str,
}

#[async_trait]
impl DeviceCodePoll<OAuthToken> for DevicePoll<'_> {
    async fn poll(&self) -> DeviceCodePollResult<OAuthToken> {
        let body = form_body(&[
            ("grant_type", OAUTH_DEVICE_CODE_GRANT_TYPE),
            ("client_id", OAUTH_CLIENT_ID),
            ("device_code", self.device_code),
        ]);
        let response = match send(
            self.context,
            "POST",
            &format!("{}/v1/oauth/token", self.gateway),
            &[
                ("accept", "application/json"),
                ("content-type", "application/x-www-form-urlencoded"),
            ],
            body,
            None,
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
        if response.is_ok() {
            return DeviceCodePollResult::Complete(credential_from_token_response(
                self.context,
                &response,
            ));
        }
        let failure = read_oauth_response_error(&response, "Radius OAuth token request failed");
        let json = response.json().unwrap_or(JsonValue::Null);
        let oauth_error = json
            .get("error")
            .and_then(JsonValue::as_str)
            .map(str::to_string);
        match oauth_error.as_deref() {
            Some("authorization_pending") => DeviceCodePollResult::Pending,
            Some("slow_down") => DeviceCodePollResult::SlowDown {
                interval_seconds: None,
            },
            Some("expired_token") => DeviceCodePollResult::Failed {
                message: "Device authorization expired.".to_string(),
            },
            Some("access_denied") => DeviceCodePollResult::Failed {
                message: "Device authorization was denied.".to_string(),
            },
            // Anything else is the gateway's failure, reported as it stands.
            _ => DeviceCodePollResult::Failed {
                message: failure.message,
            },
        }
    }
}

/// The credential a token response yields: the pair, the expiry with its one-minute skew, and the
/// granted scope.
fn credential_from_token_response(context: &OAuthContext, response: &OAuthResponse) -> OAuthToken {
    let json = response.json().unwrap_or(JsonValue::Null);
    let field = |name: &str| {
        json.get(name)
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let expires_in = json
        .get("expires_in")
        .and_then(JsonValue::as_number)
        .map_or(0.0, dpi_ai_core::JsNumber::get);
    let mut extra = Extra::new();
    if let Some(scope) = json.get("scope") {
        extra.insert("scope", scope.clone());
    }
    OAuthToken {
        access: field("access_token"),
        refresh: field("refresh_token"),
        expires: dpi_ai_core::JsNumber::new(
            context.clock.now_ms() + expires_in * 1000.0 - TOKEN_EXPIRY_SKEW_MS,
        ),
        extra,
    }
}
