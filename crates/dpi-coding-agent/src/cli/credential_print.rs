// Resolves a configured provider API key or OAuth bearer token (`dpi auth print-*`), ported from
// `cli/credential-print.ts`.

use std::collections::HashMap;

use dpi_ai::auth::{AuthResolutionOverrides, AuthTarget};
use dpi_ai_core::{AnyModel, JsNumber, Model};

use crate::cli::args::Args;
use crate::cli::auth_command::{
    AuthCommandError, AuthCommandKind, get_auth_credential, validate_auth_command_args,
};
use crate::core::model_resolver::{
    ModelReferenceRequest, ModelReferenceResult, ResolveCliModelOptions, ThinkingSuffixPolicy,
    resolve_cli_model, resolve_model_reference,
};
use crate::core::model_runtime::ModelRuntime;

/// Default minimum remaining lifetime for printed OAuth bearer tokens (30 minutes).
pub const DEFAULT_BEARER_TOKEN_MIN_EXPIRY_MS: u64 = 30 * 60_000;

/// Resolves one configured provider credential (`ApiKey` or `BearerToken`).
///
/// # Errors
/// Returns [`AuthCommandError`] when arguments, model lookup, or credential types fail validation.
pub async fn resolve_credential_for_print(
    args: &Args,
    model_runtime: &ModelRuntime,
    kind: AuthCommandKind,
    min_expiry_ms: Option<u64>,
) -> Result<String, AuthCommandError> {
    if kind == AuthCommandKind::Check {
        return Err(AuthCommandError::new(
            "resolve_credential_for_print does not support auth check",
        ));
    }

    // `ModelRuntime.create` rebuilds the provider table before it returns, so a provider declared in
    // `models.json` exists by the time `resolveCredentialForPrint` looks it up. `ModelRuntime::build`
    // loads the config without composing (the session path composes through `refresh`), and this
    // path's runtime is built by the host, so the composition happens here.
    model_runtime.rebuild_providers();

    let (cli_provider, cli_model) = validate_auth_command_args(args, kind)?;
    let stored = model_runtime
        .list_credentials()
        .await
        .map_err(|err| AuthCommandError::new(err.message))?;
    let credential_types: HashMap<String, String> = stored
        .into_iter()
        .map(|entry| (entry.provider_id, entry.kind))
        .collect();

    let mut targets: Vec<(String, Option<Model>)> = Vec::new();
    if let Some(provider_id) = cli_provider.as_deref() {
        let Some(provider) = model_runtime.get_provider(provider_id) else {
            return Err(AuthCommandError::new(format!(
                "Unknown provider \"{provider_id}\". Use --list-models to see available providers."
            )));
        };
        if let Some(model_ref) = cli_model.as_deref() {
            let models = model_runtime.get_models(None);
            let resolved = resolve_cli_model(&ResolveCliModelOptions {
                cli_provider: Some(provider.id.as_str()),
                cli_model: Some(model_ref),
                cli_thinking: None,
                inline_api_key: false,
                models: &models,
                has_configured_auth: &|id| model_runtime.has_configured_auth(id),
            });
            let Some(model) = resolved.model else {
                return Err(AuthCommandError::new(resolved.error.unwrap_or_else(|| {
                    "Unable to resolve the requested provider/model".to_owned()
                })));
            };
            targets.push((provider.id.clone(), Some(model)));
        } else {
            targets.push((provider.id.clone(), None));
        }
    } else {
        let model_ref = cli_model.as_deref().unwrap_or_default();
        let models = model_runtime.get_models(None);
        for provider in model_runtime.get_providers() {
            if !credential_types.contains_key(&provider.id) {
                continue;
            }
            if let ModelReferenceResult::Resolved { model, .. } = resolve_model_reference(
                &ModelReferenceRequest {
                    text: model_ref.to_owned(),
                    provider: Some(provider.id.clone()),
                    thinking_suffix: ThinkingSuffixPolicy::Strict,
                    fuzzy: true,
                },
                &models,
                &|_| true,
            ) {
                targets.push((provider.id.clone(), Some(model)));
            }
        }
        if targets.is_empty() {
            return Err(AuthCommandError::new(format!(
                "Model \"{model_ref}\" not found. Use --list-models to see available models."
            )));
        }
    }

    let mut credentials: Vec<(String, String)> = Vec::new();
    for (provider_id, model) in &targets {
        let kind_str = credential_types.get(provider_id).map(String::as_str);
        if kind == AuthCommandKind::ApiKey && kind_str == Some("oauth") {
            continue;
        }
        if kind == AuthCommandKind::BearerToken && kind_str != Some("oauth") {
            continue;
        }

        let overrides = AuthResolutionOverrides {
            min_oauth_validity_ms: (kind == AuthCommandKind::BearerToken).then(|| {
                JsNumber::new(min_expiry_ms.unwrap_or(DEFAULT_BEARER_TOKEN_MIN_EXPIRY_MS) as f64)
            }),
            ..AuthResolutionOverrides::default()
        };
        let auth = match model {
            Some(m) => {
                let any = AnyModel::Chat(m.clone());
                model_runtime
                    .get_auth(AuthTarget::Model(&any), overrides)
                    .await
            }
            None => {
                model_runtime
                    .get_auth(AuthTarget::Provider(provider_id), overrides)
                    .await
            }
        }
        .map_err(|err| AuthCommandError::new(err.message))?;

        if let Some(value) = get_auth_credential(auth.as_ref()) {
            credentials.push((provider_id.clone(), value));
        }
    }

    if credentials.len() == 1 {
        return Ok(credentials.into_iter().next().expect("one").1);
    }
    if credentials.is_empty() {
        if let Some(provider_id) = targets.first().map(|(id, _)| id.as_str()) {
            let kind_str = credential_types.get(provider_id).map(String::as_str);
            if cli_provider.is_some()
                && kind == AuthCommandKind::ApiKey
                && kind_str == Some("oauth")
            {
                return Err(AuthCommandError::new(format!(
                    "Provider \"{provider_id}\" is configured with OAuth, not an API key"
                )));
            }
            if cli_provider.is_some()
                && kind == AuthCommandKind::BearerToken
                && kind_str != Some("oauth")
            {
                return Err(AuthCommandError::new(format!(
                    "Provider \"{provider_id}\" is not configured with an OAuth bearer token"
                )));
            }
        }
        let kind_label = if kind == AuthCommandKind::ApiKey {
            "API key"
        } else {
            "OAuth bearer token"
        };
        return Err(AuthCommandError::new(format!(
            "No usable {kind_label} is configured"
        )));
    }

    let matched = credentials
        .iter()
        .map(|(id, _)| id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Err(AuthCommandError::new(format!(
        "Multiple configured providers matched ({matched}). Specify --provider."
    )))
}
