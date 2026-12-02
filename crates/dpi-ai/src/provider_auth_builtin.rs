// The built-in providers' api-key auth flows that are not `envApiKeyAuth`: `auth/*.ts` as the
// provider modules compose them.
//
// Four providers resolve a credential differently from "first set environment variable wins", and
// the difference is observable, so each is its own type here:
//
//   * Anthropic: `ANTHROPIC_AUTH_TOKEN` is a bearer token, not an api key, so it resolves to an
//     `Authorization` header; a workload-identity federation triple resolves to provider env with no
//     credential at all.
//   * Amazon Bedrock: a bearer token or the AWS credential chain. Both are ambient, so a configured
//     provider may carry no api key.
//   * Google Vertex: an api key, or Application Default Credentials plus a project and a location.
//   * Cloudflare: the api key *and* an account id (and, for the AI Gateway, a gateway id), merged per
//     field from the stored credential and the environment.
//
// Everything else is `crate::auth::EnvApiKeyAuth`, which is what the original's `envApiKeyAuth` is.

use async_trait::async_trait;
use dpi_ai_core::{ProviderEnv, ProviderHeaders};

use crate::auth::{
    ApiKeyAuth, ApiKeyCredential, AuthContext, AuthEvent, AuthInfoLink, AuthInteraction,
    AuthPrompt, AuthResult, AuthSelectOption, ModelAuth, ModelsError, Signal,
};

/// `ANTHROPIC_AUTH_TOKEN`.
const ANTHROPIC_AUTH_TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";
/// `ANTHROPIC_OAUTH_TOKEN`.
const ANTHROPIC_OAUTH_TOKEN: &str = "ANTHROPIC_OAUTH_TOKEN";
/// `ANTHROPIC_API_KEY`.
const ANTHROPIC_API_KEY: &str = "ANTHROPIC_API_KEY";

/// `anthropicApiKeyAuth`.
#[derive(Debug, Default)]
pub struct AnthropicApiKeyAuth;

#[async_trait]
impl ApiKeyAuth for AnthropicApiKeyAuth {
    fn name(&self) -> &str {
        "Anthropic API key"
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<Option<ApiKeyCredential>, ModelsError> {
        let key = interaction
            .prompt(&AuthPrompt::Secret {
                message: "Enter Anthropic API key".to_string(),
                placeholder: None,
            })
            .await?;
        Ok(Some(ApiKeyCredential {
            key: Some(key),
            env: None,
            extra: dpi_ai_core::Extra::new(),
        }))
    }

    async fn resolve(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
        signal: &Signal,
    ) -> Result<Option<AuthResult>, ModelsError> {
        signal.check()?;
        if let Some(key) = credential.and_then(|credential| credential.key.as_ref()) {
            return Ok(Some(AuthResult {
                auth: ModelAuth {
                    api_key: Some(key.clone()),
                    ..ModelAuth::default()
                },
                env: credential.and_then(|credential| credential.env.clone()),
                source: Some("stored credential".to_string()),
                extra: dpi_ai_core::Extra::new(),
            }));
        }

        if let Some(token) = ctx.env(ANTHROPIC_AUTH_TOKEN).await {
            signal.check()?;
            let mut headers = ProviderHeaders::new();
            headers.insert("Authorization".to_string(), Some(format!("Bearer {token}")));
            return Ok(Some(AuthResult {
                auth: ModelAuth {
                    headers: Some(headers),
                    ..ModelAuth::default()
                },
                env: None,
                source: Some(ANTHROPIC_AUTH_TOKEN.to_string()),
                extra: dpi_ai_core::Extra::new(),
            }));
        }

        for env_var in [ANTHROPIC_OAUTH_TOKEN, ANTHROPIC_API_KEY] {
            if let Some(api_key) = ctx.env(env_var).await {
                signal.check()?;
                return Ok(Some(AuthResult {
                    auth: ModelAuth {
                        api_key: Some(api_key),
                        ..ModelAuth::default()
                    },
                    env: None,
                    source: Some(env_var.to_string()),
                    extra: dpi_ai_core::Extra::new(),
                }));
            }
        }

        // Workload identity federation: the Anthropic SDK exchanges the identity token itself, so the
        // ids travel as provider env and the credential is empty. Last in line, so keys and
        // `ANTHROPIC_AUTH_TOKEN` keep winning, as in the SDK.
        let mut federation = ProviderEnv::new();
        for env_var in [
            "ANTHROPIC_FEDERATION_RULE_ID",
            "ANTHROPIC_ORGANIZATION_ID",
            "ANTHROPIC_IDENTITY_TOKEN_FILE",
        ] {
            match ctx.env(env_var).await {
                Some(value) => federation.insert(env_var.to_string(), value),
                None => return Ok(None),
            };
        }
        for env_var in ["ANTHROPIC_SERVICE_ACCOUNT_ID", "ANTHROPIC_WORKSPACE_ID"] {
            if let Some(value) = ctx.env(env_var).await {
                federation.insert(env_var.to_string(), value);
            }
        }
        Ok(Some(AuthResult {
            auth: ModelAuth::default(),
            env: Some(federation),
            source: Some("workload identity federation".to_string()),
            extra: dpi_ai_core::Extra::new(),
        }))
    }
}

/// `bedrockAuth`: a bearer token, or one of the AWS SDK's ambient credential sources.
#[derive(Debug, Default)]
pub struct BedrockAuth;

#[async_trait]
impl ApiKeyAuth for BedrockAuth {
    fn name(&self) -> &str {
        "AWS credentials or bearer token"
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<Option<ApiKeyCredential>, ModelsError> {
        let method = interaction
            .prompt(&AuthPrompt::Select {
                message: "Select Amazon Bedrock authentication method:".to_string(),
                options: vec![
                    AuthSelectOption {
                        id: "bearer-token".to_string(),
                        label: "Bearer token".to_string(),
                        description: None,
                    },
                    AuthSelectOption {
                        id: "aws-profile".to_string(),
                        label: "AWS profile".to_string(),
                        description: None,
                    },
                    AuthSelectOption {
                        id: "credential-chain".to_string(),
                        label: "Existing AWS credential chain".to_string(),
                        description: None,
                    },
                ],
            })
            .await?;
        if method == "bearer-token" {
            let key = interaction
                .prompt(&AuthPrompt::Secret {
                    message: "Enter Amazon Bedrock bearer token".to_string(),
                    placeholder: None,
                })
                .await?;
            return Ok(Some(ApiKeyCredential {
                key: Some(key),
                env: None,
                extra: dpi_ai_core::Extra::new(),
            }));
        }
        interaction.notify(AuthEvent::Info {
            message:
                "Amazon Bedrock supports AWS profiles, IAM credentials, and role-based credentials."
                    .to_string(),
            links: vec![AuthInfoLink {
                url:
                    "https://docs.aws.amazon.com/sdkref/latest/guide/standardized-credentials.html"
                        .to_string(),
                label: Some("AWS credential provider chain".to_string()),
            }],
        });
        if method == "aws-profile" {
            let profile = interaction
                .prompt(&AuthPrompt::Text {
                    message: "Enter AWS profile name".to_string(),
                    placeholder: None,
                })
                .await?;
            let mut env = ProviderEnv::new();
            env.insert("AWS_PROFILE".to_string(), profile);
            return Ok(Some(ApiKeyCredential {
                key: None,
                env: Some(env),
                extra: dpi_ai_core::Extra::new(),
            }));
        }
        if method != "credential-chain" {
            return Err(ModelsError::new(
                crate::auth::ModelsErrorCode::Auth,
                format!("Unknown Amazon Bedrock auth method: {method}"),
            ));
        }
        interaction
            .prompt(&AuthPrompt::Text {
                message: "Configure AWS credentials, then press Enter to continue".to_string(),
                placeholder: None,
            })
            .await?;
        Ok(Some(ApiKeyCredential {
            key: None,
            env: None,
            extra: dpi_ai_core::Extra::new(),
        }))
    }

    async fn resolve(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
        signal: &Signal,
    ) -> Result<Option<AuthResult>, ModelsError> {
        signal.check()?;
        if let Some(key) = credential.and_then(|credential| credential.key.as_ref()) {
            return Ok(Some(AuthResult {
                auth: ModelAuth {
                    api_key: Some(key.clone()),
                    ..ModelAuth::default()
                },
                env: credential.and_then(|credential| credential.env.clone()),
                source: Some("stored credential".to_string()),
                extra: dpi_ai_core::Extra::new(),
            }));
        }
        let stored_profile = credential
            .and_then(|credential| credential.env.as_ref())
            .and_then(|env| env.get("AWS_PROFILE"))
            .cloned();
        let from_stored = stored_profile.is_some();
        let env = |name: &'static str| async move {
            signal.check()?;
            let value = ctx.env(name).await;
            signal.check()?;
            Ok::<_, ModelsError>(value)
        };
        if env("AWS_BEARER_TOKEN_BEDROCK").await?.is_some() {
            return Ok(Some(ambient("AWS_BEARER_TOKEN_BEDROCK")));
        }
        let profile = match stored_profile {
            Some(profile) => Some(profile),
            None => env("AWS_PROFILE").await?,
        };
        if profile.is_some() {
            return Ok(Some(AuthResult {
                auth: ModelAuth::default(),
                env: credential.and_then(|credential| credential.env.clone()),
                source: Some(if from_stored {
                    "stored credential".to_string()
                } else {
                    "AWS_PROFILE".to_string()
                }),
                extra: dpi_ai_core::Extra::new(),
            }));
        }
        if env("AWS_ACCESS_KEY_ID").await?.is_some()
            && env("AWS_SECRET_ACCESS_KEY").await?.is_some()
        {
            return Ok(Some(ambient("AWS access keys")));
        }
        for (source, name) in [
            ("ECS task role", "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"),
            ("ECS task role", "AWS_CONTAINER_CREDENTIALS_FULL_URI"),
            ("web identity token", "AWS_WEB_IDENTITY_TOKEN_FILE"),
        ] {
            if env(name).await?.is_some() {
                return Ok(Some(ambient(source)));
            }
        }
        Ok(None)
    }
}

/// An ambient credential: configured, but nothing to attach beyond the environment.
fn ambient(source: &str) -> AuthResult {
    AuthResult {
        auth: ModelAuth::default(),
        env: None,
        source: Some(source.to_string()),
        extra: dpi_ai_core::Extra::new(),
    }
}

/// `vertexAuth`: an api key, or Application Default Credentials with a project and a location.
#[derive(Debug, Default)]
pub struct VertexAuth;

/// `VERTEX_ADC_PATH`.
const VERTEX_ADC_PATH: &str = "~/.config/gcloud/application_default_credentials.json";

#[async_trait]
impl ApiKeyAuth for VertexAuth {
    fn name(&self) -> &str {
        "Google Cloud credentials"
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<Option<ApiKeyCredential>, ModelsError> {
        let method = interaction
            .prompt(&AuthPrompt::Select {
                message: "Select Google Vertex AI authentication method:".to_string(),
                options: vec![
                    AuthSelectOption {
                        id: "api-key".to_string(),
                        label: "Google Cloud API key".to_string(),
                        description: None,
                    },
                    AuthSelectOption {
                        id: "adc".to_string(),
                        label: "Application Default Credentials".to_string(),
                        description: None,
                    },
                    AuthSelectOption {
                        id: "service-account".to_string(),
                        label: "Service account credentials file".to_string(),
                        description: None,
                    },
                ],
            })
            .await?;
        if method == "api-key" {
            let key = interaction
                .prompt(&AuthPrompt::Secret {
                    message: "Enter Google Cloud API key".to_string(),
                    placeholder: None,
                })
                .await?;
            return Ok(Some(ApiKeyCredential {
                key: Some(key),
                env: None,
                extra: dpi_ai_core::Extra::new(),
            }));
        }
        if method != "adc" && method != "service-account" {
            return Err(ModelsError::new(
                crate::auth::ModelsErrorCode::Auth,
                format!("Unknown Google Vertex AI auth method: {method}"),
            ));
        }
        interaction.notify(AuthEvent::Info {
            message: if method == "adc" {
                "Run `gcloud auth application-default login`, then provide the project and location."
                    .to_string()
            } else {
                "Provide a service account credentials file, project, and location.".to_string()
            },
            links: vec![AuthInfoLink {
                url: "https://cloud.google.com/docs/authentication/provide-credentials-adc"
                    .to_string(),
                label: Some("Application Default Credentials".to_string()),
            }],
        });
        let project = interaction
            .prompt(&AuthPrompt::Text {
                message: "Enter Google Cloud project ID".to_string(),
                placeholder: None,
            })
            .await?;
        let location = interaction
            .prompt(&AuthPrompt::Text {
                message: "Enter Google Cloud location".to_string(),
                placeholder: None,
            })
            .await?;
        let credentials_path = if method == "service-account" {
            Some(
                interaction
                    .prompt(&AuthPrompt::Text {
                        message: "Enter service account credentials file path".to_string(),
                        placeholder: None,
                    })
                    .await?,
            )
        } else {
            None
        };
        let mut env = ProviderEnv::new();
        env.insert("GOOGLE_CLOUD_PROJECT".to_string(), project);
        env.insert("GOOGLE_CLOUD_LOCATION".to_string(), location);
        if let Some(path) = credentials_path {
            env.insert("GOOGLE_APPLICATION_CREDENTIALS".to_string(), path);
        }
        Ok(Some(ApiKeyCredential {
            key: None,
            env: Some(env),
            extra: dpi_ai_core::Extra::new(),
        }))
    }

    async fn resolve(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
        signal: &Signal,
    ) -> Result<Option<AuthResult>, ModelsError> {
        signal.check()?;
        let stored_key = credential.and_then(|credential| credential.key.clone());
        let key = match stored_key.clone() {
            Some(key) => Some(key),
            None => ctx.env("GOOGLE_CLOUD_API_KEY").await,
        };
        if let Some(key) = key {
            signal.check()?;
            return Ok(Some(AuthResult {
                auth: ModelAuth {
                    api_key: Some(key),
                    ..ModelAuth::default()
                },
                env: None,
                source: Some(if stored_key.is_some() {
                    "stored credential".to_string()
                } else {
                    "GOOGLE_CLOUD_API_KEY".to_string()
                }),
                extra: dpi_ai_core::Extra::new(),
            }));
        }

        let credential_env = credential.and_then(|credential| credential.env.as_ref());
        let adc_path =
            match credential_env.and_then(|env| env.get("GOOGLE_APPLICATION_CREDENTIALS")) {
                Some(path) => path.clone(),
                None => ctx
                    .env("GOOGLE_APPLICATION_CREDENTIALS")
                    .await
                    .unwrap_or_else(|| VERTEX_ADC_PATH.to_string()),
            };
        signal.check()?;
        let has_credentials = ctx.file_exists(&adc_path).await;
        signal.check()?;
        let project = credential_env
            .and_then(|env| env.get("GOOGLE_CLOUD_PROJECT"))
            .cloned()
            .or(ctx.env("GOOGLE_CLOUD_PROJECT").await)
            .or(ctx.env("GCLOUD_PROJECT").await);
        let location = credential_env
            .and_then(|env| env.get("GOOGLE_CLOUD_LOCATION"))
            .cloned()
            .or(ctx.env("GOOGLE_CLOUD_LOCATION").await);
        if has_credentials && project.is_some() && location.is_some() {
            return Ok(Some(AuthResult {
                auth: ModelAuth::default(),
                env: credential_env.cloned(),
                source: Some(if credential.is_some() {
                    "stored credential".to_string()
                } else {
                    "gcloud application default credentials".to_string()
                }),
                extra: dpi_ai_core::Extra::new(),
            }));
        }
        Ok(None)
    }
}

/// Which Cloudflare surface the credential is for: Workers AI needs an account id, the AI Gateway a
/// gateway id too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudflareAuthKind {
    /// `cloudflareWorkersAIAuth`.
    WorkersAi,
    /// `cloudflareAIGatewayAuth`.
    AiGateway,
}

/// `cloudflareWorkersAIAuth` / `cloudflareAIGatewayAuth`.
#[derive(Debug)]
pub struct CloudflareAuth {
    kind: CloudflareAuthKind,
}

impl CloudflareAuth {
    /// The auth for one Cloudflare surface.
    #[must_use]
    pub fn new(kind: CloudflareAuthKind) -> Self {
        Self { kind }
    }
}

impl Default for CloudflareAuth {
    fn default() -> Self {
        Self::new(CloudflareAuthKind::WorkersAi)
    }
}

#[async_trait]
impl ApiKeyAuth for CloudflareAuth {
    fn name(&self) -> &str {
        "Cloudflare API key"
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<Option<ApiKeyCredential>, ModelsError> {
        let key = interaction
            .prompt(&AuthPrompt::Secret {
                message: "Enter Cloudflare API key".to_string(),
                placeholder: None,
            })
            .await?;
        let account_id = interaction
            .prompt(&AuthPrompt::Text {
                message: "Enter Cloudflare account ID".to_string(),
                placeholder: None,
            })
            .await?;
        let mut env = ProviderEnv::new();
        env.insert("CLOUDFLARE_ACCOUNT_ID".to_string(), account_id);
        if self.kind == CloudflareAuthKind::AiGateway {
            let gateway_id = interaction
                .prompt(&AuthPrompt::Text {
                    message: "Enter Cloudflare AI Gateway ID".to_string(),
                    placeholder: None,
                })
                .await?;
            env.insert("CLOUDFLARE_GATEWAY_ID".to_string(), gateway_id);
        }
        Ok(Some(ApiKeyCredential {
            key: Some(key),
            env: Some(env),
            extra: dpi_ai_core::Extra::new(),
        }))
    }

    async fn resolve(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
        signal: &Signal,
    ) -> Result<Option<AuthResult>, ModelsError> {
        // Per-field merge: a stored key still picks up the account and gateway ids from the
        // environment, which is the original's `resolveValue`.
        let resolve_value = |name: &'static str| async move {
            let from_credential = credential.map(|credential| {
                if name == "CLOUDFLARE_API_KEY" {
                    credential.key.clone()
                } else {
                    credential
                        .env
                        .as_ref()
                        .and_then(|env| env.get(name))
                        .cloned()
                }
            });
            if let Some(Some(value)) = from_credential {
                return Ok::<_, ModelsError>(Some(value));
            }
            signal.check()?;
            let value = ctx.env(name).await;
            signal.check()?;
            Ok(value)
        };
        let api_key = resolve_value("CLOUDFLARE_API_KEY").await?;
        let account_id = resolve_value("CLOUDFLARE_ACCOUNT_ID").await?;
        let gateway_id = if self.kind == CloudflareAuthKind::AiGateway {
            resolve_value("CLOUDFLARE_GATEWAY_ID").await?
        } else {
            None
        };
        let Some(api_key) = api_key else {
            return Ok(None);
        };
        let Some(account_id) = account_id else {
            return Ok(None);
        };
        if self.kind == CloudflareAuthKind::AiGateway && gateway_id.is_none() {
            return Ok(None);
        }
        let mut env = ProviderEnv::new();
        env.insert("CLOUDFLARE_ACCOUNT_ID".to_string(), account_id);
        if let Some(gateway_id) = gateway_id {
            env.insert("CLOUDFLARE_GATEWAY_ID".to_string(), gateway_id);
        }
        Ok(Some(AuthResult {
            auth: ModelAuth {
                api_key: Some(api_key),
                ..ModelAuth::default()
            },
            env: Some(env),
            source: Some(if credential.is_some() {
                "stored credential".to_string()
            } else {
                "CLOUDFLARE_API_KEY".to_string()
            }),
            extra: dpi_ai_core::Extra::new(),
        }))
    }
}
