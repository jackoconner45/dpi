// The GitHub Copilot OAuth flow: `packages/ai/src/auth/oauth/github-copilot.ts`.
//
// Two steps on top of GitHub's device grant. The device grant yields a GitHub access token, which is
// exchanged at `copilot_internal/v2/token` for a Copilot token whose `proxy-ep` field names the API
// host this credential must use; the account's model catalog is then read from that host, and models
// the account has not configured are enabled one by one (some, like Claude and Grok, are unusable
// until their policy says `enabled`).
//
// ## The known-model catalog
//
// `parseGitHubCopilotModelCatalog` enables only models dpi knows: `Object.hasOwn(GITHUB_COPILOT_MODELS,
// id)`. That catalog is generated from data that is not in the repository, so [`GitHubCopilotOAuth`]
// takes the ids from its caller ([`GitHubCopilotOAuth::new`], empty by default). Dropping the check
// would enable every model the server reports as unconfigured, which is a different decision.
//
// ## Rate limits
//
// Catalog and policy requests retry on 429 with `Retry-After`, doubling from 500 ms when the header
// is absent, inside a budget (`maxElapsedMs`). A refresh reads the catalog with no retries at all, so
// a throttled refresh fails instead of waiting. An HTTP-date `Retry-After` is not parsed here (there
// is no date parser in this crate); a non-numeric value ends the retry, where the original would wait
// until the named time.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use dpi_ai_core::Extra;
use dpi_ai_core::json::{JsonObject, JsonValue};

use crate::auth::{
    AuthEvent, AuthInteraction, AuthPrompt, LoginOptions, ModelAuth, ModelsError, OAuthAuth,
    OAuthToken, Signal,
};
use crate::oauth::device_code::{
    DeviceCodePoll, DeviceCodePollOptions, DeviceCodePollResult, poll_oauth_device_code_flow,
};
use crate::oauth::runtime::{
    LOGIN_CANCELLED, OAuthContext, OAuthResponse, form_body, oauth_error, send,
};
use crate::oauth::trusted_url::trusted_http_url;

const CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
const COPILOT_API_VERSION: &str = "2026-06-01";
const COPILOT_HEADERS: &[(&str, &str)] = &[
    ("User-Agent", "GitHubCopilotChat/0.35.0"),
    ("Editor-Version", "vscode/1.107.0"),
    ("Editor-Plugin-Version", "copilot-chat/0.35.0"),
    ("Copilot-Integration-Id", "vscode-chat"),
];
const USER_AGENT_HEADER: &[(&str, &str)] = &[("User-Agent", "GitHubCopilotChat/0.35.0")];
const DEFAULT_DOMAIN: &str = "github.com";
const REQUEST_TIMEOUT_MS: u64 = 5000;
const ENTERPRISE_PROMPT: &str = "GitHub Enterprise URL/domain (blank for github.com)";
const ENTERPRISE_PLACEHOLDER: &str = "company.ghe.com";
const INDIVIDUAL_BASE_URL: &str = "https://api.individual.githubcopilot.com";

/// `githubCopilotOAuth`: the Copilot flow, over one [`OAuthContext`] and the model catalog dpi knows.
#[derive(Clone)]
pub struct GitHubCopilotOAuth {
    context: OAuthContext,
    known_model_ids: Arc<HashSet<String>>,
}

impl GitHubCopilotOAuth {
    /// The flow over `context`, treating `known_model_ids` as the models dpi ships.
    #[must_use]
    pub fn new(context: OAuthContext, known_model_ids: impl IntoIterator<Item = String>) -> Self {
        Self {
            context,
            known_model_ids: Arc::new(known_model_ids.into_iter().collect()),
        }
    }
}

/// `DeviceCodeResponse`: the device grant's fields, after validation.
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    interval: Option<f64>,
    expires_in: f64,
}

/// `parseGitHubCopilotModelCatalog`: the three id lists the credential keeps.
struct ModelCatalog {
    available_model_ids: Vec<String>,
    classifier_model_ids: Vec<String>,
    policy_model_ids: Vec<String>,
}

/// One catalog entry, as the filters see it.
struct CatalogEntry {
    id: String,
    kind: Option<String>,
    picker_enabled: bool,
    policy_state: Option<String>,
}

/// `retryPolicy`: the retry budget for one request.
#[derive(Clone, Copy)]
struct RetryPolicy {
    max_retries: u32,
    max_elapsed_ms: u64,
}

/// The URLs one domain serves.
struct DomainUrls {
    device_code_url: String,
    access_token_url: String,
    copilot_token_url: String,
}

/// `getUrls`: GitHub's and Copilot's endpoints for one domain.
fn domain_urls(domain: &str) -> DomainUrls {
    DomainUrls {
        device_code_url: format!("https://{domain}/login/device/code"),
        access_token_url: format!("https://{domain}/login/oauth/access_token"),
        copilot_token_url: format!("https://api.{domain}/copilot_internal/v2/token"),
    }
}

#[async_trait]
impl OAuthAuth for GitHubCopilotOAuth {
    fn name(&self) -> &str {
        "GitHub Copilot"
    }

    fn is_subscription(&self) -> bool {
        true
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        _options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        let input = interaction
            .prompt(&AuthPrompt::Text {
                message: ENTERPRISE_PROMPT.to_string(),
                placeholder: Some(ENTERPRISE_PLACEHOLDER.to_string()),
            })
            .await?;
        self.context.check_cancelled()?;
        let trimmed = crate::js::trim(&input);
        let enterprise_domain = normalize_domain(&input);
        if !trimmed.is_empty() && enterprise_domain.is_none() {
            return Err(oauth_error("Invalid GitHub Enterprise URL/domain"));
        }
        let domain = enterprise_domain
            .clone()
            .unwrap_or_else(|| DEFAULT_DOMAIN.to_string());

        let device = self.start_device_flow(&domain).await?;
        interaction.notify(AuthEvent::DeviceCode {
            user_code: device.user_code.clone(),
            verification_uri: device.verification_uri.clone(),
            open_browser_on_confirm: None,
            copy_code_on_confirm: None,
            interval_seconds: device.interval.map(dpi_ai_core::JsNumber::new),
            expires_in_seconds: Some(dpi_ai_core::JsNumber::new(device.expires_in)),
        });

        let github_access_token = self.poll_access_token(&domain, &device).await?;
        let credentials = self
            .refresh_copilot_access_token(&github_access_token, enterprise_domain.as_deref())
            .await?;
        let access = credentials.access.clone();
        let models = self
            .fetch_models(
                &access,
                enterprise_domain.as_deref(),
                RetryPolicy {
                    max_retries: 2,
                    max_elapsed_ms: 5000,
                },
            )
            .await?;
        let mut enabled_model_ids = Vec::new();
        if !models.policy_model_ids.is_empty() {
            interaction.notify(AuthEvent::Progress {
                message: "Enabling models...".to_string(),
            });
            enabled_model_ids = self
                .enable_models(
                    &access,
                    &models.policy_model_ids,
                    enterprise_domain.as_deref(),
                )
                .await?;
        }
        let mut available = models.available_model_ids.clone();
        for id in enabled_model_ids {
            if !available.contains(&id) {
                available.push(id);
            }
        }
        let mut extra = credentials.extra;
        extra.insert(
            "availableModelIds",
            JsonValue::Array(available.into_iter().map(JsonValue::String).collect()),
        );
        extra.insert(
            "availableClassifierModelIds",
            JsonValue::Array(
                models
                    .classifier_model_ids
                    .into_iter()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        Ok(OAuthToken {
            extra,
            ..credentials
        })
    }

    async fn refresh(
        &self,
        token: &OAuthToken,
        signal: &Signal,
    ) -> Result<OAuthToken, ModelsError> {
        signal.check()?;
        let enterprise_domain = enterprise_domain_of(token);
        let credentials = self
            .refresh_copilot_access_token(&token.refresh, enterprise_domain.as_deref())
            .await?;
        let models = self
            .fetch_models(
                &credentials.access,
                enterprise_domain.as_deref(),
                RetryPolicy {
                    max_retries: 0,
                    max_elapsed_ms: 0,
                },
            )
            .await?;
        let mut extra = credentials.extra;
        extra.insert(
            "availableModelIds",
            JsonValue::Array(
                models
                    .available_model_ids
                    .into_iter()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        extra.insert(
            "availableClassifierModelIds",
            JsonValue::Array(
                models
                    .classifier_model_ids
                    .into_iter()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        Ok(OAuthToken {
            extra,
            ..credentials
        })
    }

    /// The credential-specific proxy endpoint for each request.
    async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
        Ok(ModelAuth {
            api_key: Some(token.access.clone()),
            base_url: Some(copilot_base_url(
                Some(&token.access),
                enterprise_domain_of(token).as_deref(),
            )),
            ..ModelAuth::default()
        })
    }
}

impl GitHubCopilotOAuth {
    /// `startDeviceFlow`: the form request and the field validation.
    async fn start_device_flow(&self, domain: &str) -> Result<DeviceCodeResponse, ModelsError> {
        let urls = domain_urls(domain);
        let mut headers: Vec<(&str, &str)> = vec![
            ("Accept", "application/json"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ];
        headers.extend_from_slice(USER_AGENT_HEADER);
        let response = send(
            &self.context,
            "POST",
            &urls.device_code_url,
            &headers,
            form_body(&[("client_id", CLIENT_ID), ("scope", "read:user")]),
            None,
        )
        .await?;
        let json = fetch_json(&response)?;
        let Some(JsonValue::Object(_)) = Some(&json) else {
            return Err(oauth_error("Invalid device code response"));
        };
        let device_code = json.get("device_code").and_then(JsonValue::as_str);
        let user_code = json.get("user_code").and_then(JsonValue::as_str);
        let verification_uri = json.get("verification_uri").and_then(JsonValue::as_str);
        let interval = json.get("interval");
        let expires_in = json.get("expires_in").and_then(JsonValue::as_number);
        let (Some(device_code), Some(user_code), Some(verification_uri), Some(expires_in)) =
            (device_code, user_code, verification_uri, expires_in)
        else {
            return Err(oauth_error("Invalid device code response fields"));
        };
        // `interval` may be absent, but if present it has to be a number.
        let interval = match interval {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::Number(number)) => Some(number.get()),
            Some(_) => return Err(oauth_error("Invalid device code response fields")),
        };
        let Some(trusted) = trusted_http_url(verification_uri) else {
            return Err(oauth_error(
                "Untrusted verification_uri in device code response",
            ));
        };
        Ok(DeviceCodeResponse {
            device_code: device_code.to_string(),
            user_code: user_code.to_string(),
            verification_uri: trusted,
            interval,
            expires_in: expires_in.get(),
        })
    }

    /// `pollForGitHubAccessToken`: the device grant's poll loop.
    async fn poll_access_token(
        &self,
        domain: &str,
        device: &DeviceCodeResponse,
    ) -> Result<String, ModelsError> {
        let poll = AccessTokenPoll {
            context: &self.context,
            access_token_url: domain_urls(domain).access_token_url,
            device,
        };
        poll_oauth_device_code_flow(
            DeviceCodePollOptions {
                interval_seconds: device.interval,
                expires_in_seconds: Some(device.expires_in),
                wait_before_first_poll: true,
            },
            &poll,
            &self.context,
            &Signal::default(),
        )
        .await
    }

    /// `refreshGitHubCopilotAccessToken`: the GitHub token exchanged for a Copilot token.
    async fn refresh_copilot_access_token(
        &self,
        refresh_token: &str,
        enterprise_domain: Option<&str>,
    ) -> Result<OAuthToken, ModelsError> {
        let domain = enterprise_domain.unwrap_or(DEFAULT_DOMAIN);
        let urls = domain_urls(domain);
        let authorization = format!("Bearer {refresh_token}");
        let mut headers: Vec<(&str, &str)> = vec![
            ("Accept", "application/json"),
            ("Authorization", &authorization),
        ];
        headers.extend_from_slice(COPILOT_HEADERS);
        let response = send(
            &self.context,
            "GET",
            &urls.copilot_token_url,
            &headers,
            String::new(),
            None,
        )
        .await?;
        let json = fetch_json(&response)?;
        let token = json.get("token").and_then(JsonValue::as_str);
        let expires_at = json.get("expires_at").and_then(JsonValue::as_number);
        let (Some(token), Some(expires_at)) = (token, expires_at) else {
            return Err(oauth_error("Invalid Copilot token response fields"));
        };
        let mut extra = Extra::new();
        if let Some(enterprise_domain) = enterprise_domain {
            extra.insert("enterpriseUrl", enterprise_domain);
        }
        Ok(OAuthToken {
            refresh: refresh_token.to_string(),
            access: token.to_string(),
            expires: dpi_ai_core::JsNumber::new(expires_at.get() * 1000.0 - 5.0 * 60.0 * 1000.0),
            extra,
        })
    }

    /// `fetchGitHubCopilotModels`: the catalog, read with the retry budget the caller chooses.
    async fn fetch_models(
        &self,
        copilot_token: &str,
        enterprise_domain: Option<&str>,
        retry_policy: RetryPolicy,
    ) -> Result<ModelCatalog, ModelsError> {
        let base_url = copilot_base_url(Some(copilot_token), enterprise_domain);
        // Some Individual accounts report every picker flag false despite enabled policies; the
        // fallback is limited to that endpoint so other account types keep strict picker semantics.
        let allow_policy_fallback = base_url == INDIVIDUAL_BASE_URL;
        let authorization = format!("Bearer {copilot_token}");
        let mut headers: Vec<(&str, &str)> = vec![
            ("Accept", "application/json"),
            ("Authorization", &authorization),
        ];
        headers.extend_from_slice(COPILOT_HEADERS);
        headers.push(("X-GitHub-Api-Version", COPILOT_API_VERSION));
        let response = self
            .fetch_with_rate_limit_retry(&format!("{base_url}/models"), &headers, retry_policy)
            .await?;
        if !response.is_ok() {
            return Err(oauth_error(format!(
                "{} {}: {}",
                response.status, response.status_text, response.body
            )));
        }
        let json = response.json().unwrap_or(JsonValue::Null);
        self.parse_catalog(&json, allow_policy_fallback)
    }

    /// `parseGitHubCopilotModelCatalog`: the account's chat models, decision models and policy ids.
    fn parse_catalog(
        &self,
        raw: &JsonValue,
        allow_policy_fallback: bool,
    ) -> Result<ModelCatalog, ModelsError> {
        let Some(JsonValue::Array(data)) = raw.get("data") else {
            return Err(oauth_error("Invalid Copilot models response"));
        };
        let entries: Vec<CatalogEntry> = data
            .iter()
            .filter_map(|item| {
                let id = item.get("id").and_then(JsonValue::as_str)?;
                let capabilities = item.get("capabilities");
                if capabilities
                    .and_then(|capabilities| capabilities.get("supports"))
                    .and_then(|supports| supports.get("tool_calls"))
                    .and_then(JsonValue::as_bool)
                    == Some(false)
                {
                    return None;
                }
                Some(CatalogEntry {
                    id: id.to_string(),
                    kind: capabilities
                        .and_then(|capabilities| capabilities.get("type"))
                        .and_then(JsonValue::as_str)
                        .map(str::to_string),
                    picker_enabled: item
                        .get("model_picker_enabled")
                        .and_then(JsonValue::as_bool)
                        == Some(true),
                    policy_state: item
                        .get("policy")
                        .and_then(|policy| policy.get("state"))
                        .and_then(JsonValue::as_str)
                        .map(str::to_string),
                })
            })
            .collect();
        let classifier_model_ids = entries
            .iter()
            .filter(|entry| {
                entry.kind.as_deref() == Some("decisions")
                    && entry.policy_state.as_deref() != Some("disabled")
            })
            .map(|entry| entry.id.clone())
            .collect();
        let picker_model_ids: Vec<String> = entries
            .iter()
            .filter(|entry| {
                entry.picker_enabled && entry.policy_state.as_deref() != Some("disabled")
            })
            .map(|entry| entry.id.clone())
            .collect();
        let use_policy_fallback = allow_policy_fallback && picker_model_ids.is_empty();
        let available_model_ids = if !picker_model_ids.is_empty() || !allow_policy_fallback {
            picker_model_ids
        } else {
            entries
                .iter()
                .filter(|entry| entry.policy_state.as_deref() == Some("enabled"))
                .map(|entry| entry.id.clone())
                .collect()
        };
        let policy_model_ids = entries
            .iter()
            .filter(|entry| {
                entry.policy_state.as_deref() == Some("unconfigured")
                    && self.known_model_ids.contains(&entry.id)
                    && (entry.picker_enabled || use_policy_fallback)
            })
            .map(|entry| entry.id.clone())
            .collect();
        Ok(ModelCatalog {
            available_model_ids,
            classifier_model_ids,
            policy_model_ids,
        })
    }

    /// `fetchWithRateLimitRetry`: 429 retries bounded by `maxRetries` and the elapsed budget.
    async fn fetch_with_rate_limit_retry(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        retry_policy: RetryPolicy,
    ) -> Result<OAuthResponse, ModelsError> {
        let budget = (retry_policy.max_retries > 0 && retry_policy.max_elapsed_ms > 0)
            .then_some(retry_policy.max_elapsed_ms);
        let retry_deadline = budget.map(|budget| self.context.clock.now_ms() + budget as f64);
        let mut retry = 0u32;
        loop {
            let response = send(
                &self.context,
                "GET",
                url,
                headers,
                String::new(),
                Some(REQUEST_TIMEOUT_MS),
            )
            .await?;
            if response.status != 429 || retry == retry_policy.max_retries {
                return Ok(response);
            }
            let mut delay_ms = 500.0 * 2f64.powi(i32::try_from(retry).unwrap_or(0));
            if let Some(retry_after) = response.headers.get("retry-after") {
                match retry_after.trim().parse::<f64>() {
                    // An HTTP-date cannot be parsed here, so it ends the retry rather than waiting
                    // for a delay this module cannot compute.
                    Ok(seconds) if seconds.is_finite() => delay_ms = seconds * 1000.0,
                    _ => return Ok(response),
                }
                if !delay_ms.is_finite() {
                    return Ok(response);
                }
            }
            delay_ms = delay_ms.max(0.0);
            if let Some(retry_deadline) = retry_deadline
                && delay_ms >= retry_deadline - self.context.clock.now_ms()
            {
                return Ok(response);
            }
            self.context
                .sleeper
                .sleep(delay_ms, self.context.cancel.as_ref())
                .await
                .map_err(|()| oauth_error(LOGIN_CANCELLED))?;
            retry += 1;
        }
    }

    /// `enableGitHubCopilotModels`: best-effort policy updates, stopping at the first hard failure.
    async fn enable_models(
        &self,
        token: &str,
        model_ids: &[String],
        enterprise_domain: Option<&str>,
    ) -> Result<Vec<String>, ModelsError> {
        let mut enabled = Vec::new();
        for model_id in model_ids {
            match self.enable_model(token, model_id, enterprise_domain).await {
                Ok(true) => enabled.push(model_id.clone()),
                Ok(false) => {}
                Err(error) => {
                    if self.context.is_cancelled() {
                        return Err(error);
                    }
                    break;
                }
            }
        }
        Ok(enabled)
    }

    /// `enableGitHubCopilotModel`: one policy update.
    async fn enable_model(
        &self,
        token: &str,
        model_id: &str,
        enterprise_domain: Option<&str>,
    ) -> Result<bool, ModelsError> {
        let base_url = copilot_base_url(Some(token), enterprise_domain);
        let url = format!("{base_url}/models/{model_id}/policy");
        let authorization = format!("Bearer {token}");
        let mut headers: Vec<(&str, &str)> = vec![
            ("Content-Type", "application/json"),
            ("Authorization", &authorization),
        ];
        headers.extend_from_slice(COPILOT_HEADERS);
        headers.push(("openai-intent", "chat-policy"));
        headers.push(("x-interaction-type", "chat-policy"));
        let mut state = JsonObject::new();
        state.insert("state", "enabled");
        let response = match send(
            &self.context,
            "POST",
            &url,
            &headers,
            JsonValue::Object(state).to_json_text(),
            None,
        )
        .await
        {
            Ok(response) => response,
            Err(error) => {
                return if self.context.is_cancelled() {
                    Err(error)
                } else {
                    Ok(false)
                };
            }
        };
        if response.status == 429 {
            return Err(oauth_error(format!(
                "{} {}: {}",
                response.status, response.status_text, response.body
            )));
        }
        Ok(response.is_ok())
    }
}

/// `pollForGitHubAccessToken`'s `poll`: the device grant's token request.
struct AccessTokenPoll<'a> {
    context: &'a OAuthContext,
    access_token_url: String,
    device: &'a DeviceCodeResponse,
}

#[async_trait]
impl DeviceCodePoll<String> for AccessTokenPoll<'_> {
    async fn poll(&self) -> DeviceCodePollResult<String> {
        let mut headers: Vec<(&str, &str)> = vec![
            ("Accept", "application/json"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ];
        headers.extend_from_slice(USER_AGENT_HEADER);
        let response = match send(
            self.context,
            "POST",
            &self.access_token_url,
            &headers,
            form_body(&[
                ("client_id", CLIENT_ID),
                ("device_code", &self.device.device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ]),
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
        let json = response.json();
        if let Some(access_token) = json
            .as_ref()
            .and_then(|json| json.get("access_token"))
            .and_then(JsonValue::as_str)
        {
            return DeviceCodePollResult::Complete(access_token.to_string());
        }
        if let Some(error) = json
            .as_ref()
            .and_then(|json| json.get("error"))
            .and_then(JsonValue::as_str)
        {
            let description = json
                .as_ref()
                .and_then(|json| json.get("error_description"))
                .and_then(JsonValue::as_str);
            if error == "authorization_pending" {
                return DeviceCodePollResult::Pending;
            }
            if error == "slow_down" {
                let interval = json
                    .as_ref()
                    .and_then(|json| json.get("interval"))
                    .and_then(JsonValue::as_number)
                    .map(dpi_ai_core::JsNumber::get);
                return DeviceCodePollResult::SlowDown {
                    interval_seconds: interval,
                };
            }
            let suffix =
                description.map_or_else(String::new, |description| format!(": {description}"));
            return DeviceCodePollResult::Failed {
                message: format!("Device flow failed: {error}{suffix}"),
            };
        }
        DeviceCodePollResult::Failed {
            message: "Invalid device token response".to_string(),
        }
    }
}

/// `fetchJson`: the status check every non-poll request in this flow applies.
fn fetch_json(response: &OAuthResponse) -> Result<JsonValue, ModelsError> {
    if !response.is_ok() {
        return Err(oauth_error(format!(
            "{} {}: {}",
            response.status, response.status_text, response.body
        )));
    }
    Ok(response.json().unwrap_or(JsonValue::Null))
}

/// `normalizeDomain`: the hostname of an enterprise URL or a bare domain.
fn normalize_domain(input: &str) -> Option<String> {
    let trimmed = crate::js::trim(input);
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    url::Url::parse(&candidate)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
}

/// `getBaseUrlFromToken`: the `proxy-ep` field of a Copilot token, rewritten to the API host.
fn base_url_from_token(token: &str) -> Option<String> {
    let start = token.find("proxy-ep=")? + "proxy-ep=".len();
    let value = &token[start..];
    let end = value.find(';').unwrap_or(value.len());
    let proxy_host = &value[..end];
    let api_host = proxy_host
        .strip_prefix("proxy.")
        .map_or_else(|| proxy_host.to_string(), |rest| format!("api.{rest}"));
    Some(format!("https://{api_host}"))
}

/// `getGitHubCopilotBaseUrl`: the token's endpoint, else the enterprise one, else the default.
fn copilot_base_url(token: Option<&str>, enterprise_domain: Option<&str>) -> String {
    if let Some(token) = token
        && let Some(url) = base_url_from_token(token)
    {
        return url;
    }
    match enterprise_domain {
        Some(domain) => format!("https://copilot-api.{domain}"),
        None => INDIVIDUAL_BASE_URL.to_string(),
    }
}

/// `copilotEnterpriseDomain`: the enterprise domain a stored credential names.
fn enterprise_domain_of(token: &OAuthToken) -> Option<String> {
    let enterprise_url = token
        .extra
        .get("enterpriseUrl")
        .and_then(JsonValue::as_str)?;
    if enterprise_url.is_empty() {
        return None;
    }
    normalize_domain(enterprise_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_proxy_endpoint_is_rewritten_to_the_api_host() {
        assert_eq!(
            base_url_from_token("tid=abc;exp=123;proxy-ep=proxy.enterprise.example;rest")
                .as_deref(),
            Some("https://api.enterprise.example")
        );
        assert_eq!(base_url_from_token("tid=abc"), None);
        // A token without `proxy-ep` falls through to the enterprise domain.
        assert_eq!(
            copilot_base_url(Some("tid=abc"), Some("company.ghe.com")),
            "https://copilot-api.company.ghe.com"
        );
        assert_eq!(
            copilot_base_url(None, Some("company.ghe.com")),
            "https://copilot-api.company.ghe.com"
        );
    }

    #[test]
    fn a_domain_is_a_hostname_with_or_without_a_scheme() {
        assert_eq!(
            normalize_domain("company.ghe.com").as_deref(),
            Some("company.ghe.com")
        );
        assert_eq!(
            normalize_domain(" https://company.ghe.com/path ").as_deref(),
            Some("company.ghe.com")
        );
        assert_eq!(normalize_domain("   "), None);
        assert_eq!(normalize_domain("not a domain"), None);
    }
}
