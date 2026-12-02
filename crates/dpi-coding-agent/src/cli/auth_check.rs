// Provider credential check subcommand (`pi auth check`), ported from `cli/auth-check.ts`.

use std::sync::Arc;

use dpi_ai::auth::{
    AuthCheckType, AuthResolutionOverrides, AuthTarget, Credential, CredentialStore,
};
use dpi_ai::provider_registry::Provider;
use serde::Serialize;

use crate::cli::args::Args;
use crate::cli::auth_command::{
    AuthCommandError, AuthCommandKind, get_auth_credential, validate_auth_command_args,
};
use crate::core::model_resolver::{ResolveCliModelOptions, resolve_cli_model};
use crate::core::model_runtime::{ModelRuntime, ModelRuntimeOptions};
use crate::core::runtime_credentials::RuntimeCredentials;

/// Readiness classification printed by `dpi auth check`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthCheckStatus {
    Ready,
    NotReady,
    Invalid,
}

impl AuthCheckStatus {
    /// Wire spelling of the status.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::NotReady => "not_ready",
            Self::Invalid => "invalid",
        }
    }
}

/// Failure cause when `status` is not `ready`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthCheckReason {
    ProviderNotFound,
    CredentialsNotConfigured,
    CredentialNotAvailable,
    InvalidState,
}

/// Auth type reported by `auth check`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthCheckKindLabel {
    ApiKey,
    OAuth,
}

/// JSON/status result returned by [`check_provider_auth`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthCheckResult {
    pub status: AuthCheckStatus,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<AuthCheckReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_type: Option<AuthCheckKindLabel>,
}

/// Checks whether credentials for the CLI `--provider`/`--model` target resolve cleanly.
///
/// # Errors
/// Returns [`AuthCommandError`] when arguments are invalid or `--model` cannot be resolved.
pub async fn check_provider_auth(
    args: &Args,
    model_runtime: &ModelRuntime,
    refresh: bool,
) -> Result<AuthCheckResult, AuthCommandError> {
    let (cli_provider, cli_model) = validate_auth_command_args(args, AuthCommandKind::Check)?;
    let mut provider = cli_provider;
    if let Some(model_ref) = cli_model.as_deref() {
        let models = model_runtime.get_models(None);
        let resolved = resolve_cli_model(&ResolveCliModelOptions {
            cli_provider: provider.as_deref(),
            cli_model: Some(model_ref),
            cli_thinking: None,
            inline_api_key: false,
            models: &models,
            has_configured_auth: &|id| model_runtime.has_configured_auth(id),
        });
        let Some(model) = resolved.model else {
            return Err(AuthCommandError::new(resolved.error.unwrap_or_else(|| {
                format!("Unable to resolve model \"{model_ref}\"")
            })));
        };
        provider = Some(model.provider.as_str().to_owned());
    }

    let Some(provider_id) = provider else {
        return Err(AuthCommandError::new("Unable to resolve an auth provider"));
    };

    if model_runtime.get_error().is_some() {
        return Ok(AuthCheckResult {
            status: AuthCheckStatus::Invalid,
            provider: provider_id,
            reason: Some(AuthCheckReason::InvalidState),
            auth_type: None,
        });
    }

    if model_runtime.get_provider(&provider_id).is_none() {
        return Ok(AuthCheckResult {
            status: AuthCheckStatus::NotReady,
            provider: provider_id,
            reason: Some(AuthCheckReason::ProviderNotFound),
            auth_type: None,
        });
    }

    let Some(check) = model_runtime.check_auth(&provider_id).await else {
        return Ok(AuthCheckResult {
            status: AuthCheckStatus::NotReady,
            provider: provider_id,
            reason: Some(AuthCheckReason::CredentialsNotConfigured),
            auth_type: None,
        });
    };

    if refresh {
        match model_runtime
            .get_auth(
                AuthTarget::Provider(&provider_id),
                AuthResolutionOverrides::default(),
            )
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Ok(AuthCheckResult {
                    status: AuthCheckStatus::NotReady,
                    provider: provider_id,
                    reason: Some(AuthCheckReason::CredentialsNotConfigured),
                    auth_type: None,
                });
            }
            Err(_) => {
                return Ok(AuthCheckResult {
                    status: AuthCheckStatus::Invalid,
                    provider: provider_id,
                    reason: Some(AuthCheckReason::InvalidState),
                    auth_type: None,
                });
            }
        }
    }

    let auth_type = Some(match check.kind {
        AuthCheckType::ApiKey => AuthCheckKindLabel::ApiKey,
        AuthCheckType::OAuth => AuthCheckKindLabel::OAuth,
    });
    Ok(AuthCheckResult {
        status: AuthCheckStatus::Ready,
        provider: provider_id,
        reason: None,
        auth_type,
    })
}

/// Resolves the raw credential string for `provider_id`, optionally skipping OAuth refresh.
pub async fn get_provider_credential(
    provider_id: &str,
    model_runtime: &ModelRuntime,
    credentials: &dyn CredentialStore,
    refresh: bool,
) -> Option<String> {
    if !refresh
        && let Ok(Some(Credential::OAuth { access, .. })) = credentials.read(provider_id).await
    {
        return Some(access.clone());
    }
    let resolved = model_runtime
        .get_auth(
            AuthTarget::Provider(provider_id),
            AuthResolutionOverrides::default(),
        )
        .await
        .ok()
        .flatten();
    get_auth_credential(resolved.as_ref())
}

/// Constructs an offline [`ModelRuntime`] for `dpi auth check` over `credentials`.
#[must_use]
pub fn create_auth_check_model_runtime(
    credentials: Arc<dyn CredentialStore>,
    agent_dir: &str,
    providers: Vec<Arc<Provider>>,
) -> ModelRuntime {
    let runtime_creds = Arc::new(RuntimeCredentials::new(credentials));
    let runtime = ModelRuntime::build(
        ModelRuntimeOptions {
            credentials: Some(runtime_creds),
            allow_model_network: false,
            refresh_on_create: false,
            ..ModelRuntimeOptions::default()
        },
        agent_dir,
        providers,
        // `createAuthCheckModelRuntime` composes through the same provider composer a session uses.
        // `PassthroughComposer` accepted only built-in providers, so every `models.json` provider
        // failed composition and `auth check` answered `invalid` for credentials the original reports
        // as `ready`.
        Arc::new(crate::core::provider_composer::ConfigComposer::new()),
    );
    // The constructor composes; the port's `build` only loads the config, so a `models.json` provider
    // would otherwise be missing from the table.
    runtime.rebuild_providers();
    runtime
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::auth_storage::AuthStorage;

    #[test]
    fn auth_check_status_wire_names() {
        assert_eq!(AuthCheckStatus::Ready.as_str(), "ready");
        assert_eq!(AuthCheckStatus::NotReady.as_str(), "not_ready");
        assert_eq!(AuthCheckStatus::Invalid.as_str(), "invalid");
    }

    #[tokio::test]
    async fn missing_provider_reports_not_ready() {
        let creds: Arc<dyn CredentialStore> = Arc::new(AuthStorage::in_memory(Default::default()));
        let rt = create_auth_check_model_runtime(creds, "/tmp/agent", Vec::new());
        let args = Args {
            provider: Some("unknown".to_owned()),
            ..Args::default()
        };
        let result = check_provider_auth(&args, &rt, false)
            .await
            .expect("check completes");
        assert_eq!(result.status, AuthCheckStatus::NotReady);
        assert_eq!(result.reason, Some(AuthCheckReason::ProviderNotFound));
    }
}
