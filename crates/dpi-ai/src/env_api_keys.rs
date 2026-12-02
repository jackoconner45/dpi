// Environment-variable API key discovery: `env-api-keys.ts`.
//
// The compat entry point injects an env key when the caller supplied none, and the built-in
// providers' api-key auth uses the same list. Three rules are the original's:
//
//   * The map is explicit: only the variables below count, so an unrelated `*_API_KEY` in the
//     environment cannot authenticate a provider.
//   * Anthropic's `ANTHROPIC_AUTH_TOKEN` participates in discovery and status, but **not** in
//     `getEnvApiKey`, because requests must send it as `Authorization: Bearer` rather than as the
//     provider key.
//   * Vertex and Bedrock report an ambient `<authenticated>` marker for their credential chains
//     when their environment is configured, which a caller must not inject as a literal key.
//
// Deliberate difference: the original probes the filesystem through lazily-loaded `node:fs`. A Rust
// library reads `Path::exists` directly. The Bun `/proc/self/environ` fallback has no analogue and is
// not ported; `std::env` is the runtime's environment here.

use dpi_ai_core::ProviderEnv;

/// `ANTHROPIC_AUTH_TOKEN`: sent as a bearer token, not as the api key.
pub const ANTHROPIC_AUTH_TOKEN_ENV: &str = "ANTHROPIC_AUTH_TOKEN";
/// `ANTHROPIC_OAUTH_TOKEN`.
pub const ANTHROPIC_OAUTH_TOKEN_ENV: &str = "ANTHROPIC_OAUTH_TOKEN";
/// `ANTHROPIC_API_KEY`.
pub const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
/// `ANTHROPIC_FEDERATION_RULE_ID`.
pub const ANTHROPIC_FEDERATION_RULE_ID_ENV: &str = "ANTHROPIC_FEDERATION_RULE_ID";
/// `ANTHROPIC_ORGANIZATION_ID`.
pub const ANTHROPIC_ORGANIZATION_ID_ENV: &str = "ANTHROPIC_ORGANIZATION_ID";
/// `ANTHROPIC_SERVICE_ACCOUNT_ID`.
pub const ANTHROPIC_SERVICE_ACCOUNT_ID_ENV: &str = "ANTHROPIC_SERVICE_ACCOUNT_ID";
/// `ANTHROPIC_IDENTITY_TOKEN_FILE`.
pub const ANTHROPIC_IDENTITY_TOKEN_FILE_ENV: &str = "ANTHROPIC_IDENTITY_TOKEN_FILE";
/// `ANTHROPIC_WORKSPACE_ID`.
pub const ANTHROPIC_WORKSPACE_ID_ENV: &str = "ANTHROPIC_WORKSPACE_ID";

/// The marker `getEnvApiKey` returns for a provider configured by an ambient credential chain.
pub const AMBIENT_AUTH_MARKER: &str = "<authenticated>";

/// `getApiKeyEnvVars`: the variables that can key one provider.
#[must_use]
pub fn get_api_key_env_vars(provider: &str) -> Option<&'static [&'static str]> {
    const GITHUB_COPILOT: &[&str] = &["COPILOT_GITHUB_TOKEN"];
    const ANTHROPIC: &[&str] = &[
        ANTHROPIC_AUTH_TOKEN_ENV,
        ANTHROPIC_OAUTH_TOKEN_ENV,
        ANTHROPIC_API_KEY_ENV,
    ];
    const QWEN_TOKEN_PLAN: &[&str] = &["QWEN_TOKEN_PLAN_TEAM_API_KEY", "QWEN_TOKEN_PLAN_API_KEY"];
    const QWEN_TOKEN_PLAN_CN: &[&str] = &[
        "QWEN_TOKEN_PLAN_TEAM_CN_API_KEY",
        "QWEN_TOKEN_PLAN_CN_API_KEY",
    ];
    const QWEN_TOKEN_PLAN_INDIVIDUAL: &[&str] = &[
        "QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY",
        "QWEN_TOKEN_PLAN_API_KEY",
    ];
    const QWEN_TOKEN_PLAN_INDIVIDUAL_CN: &[&str] = &[
        "QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY",
        "QWEN_TOKEN_PLAN_CN_API_KEY",
    ];
    const ANTHROPIC_TOKENS: &[&str] = ANTHROPIC;
    match provider {
        "github-copilot" => Some(GITHUB_COPILOT),
        "anthropic" => Some(ANTHROPIC_TOKENS),
        "qwen-token-plan" => Some(QWEN_TOKEN_PLAN),
        "qwen-token-plan-cn" => Some(QWEN_TOKEN_PLAN_CN),
        "qwen-token-plan-individual" => Some(QWEN_TOKEN_PLAN_INDIVIDUAL),
        "qwen-token-plan-individual-cn" => Some(QWEN_TOKEN_PLAN_INDIVIDUAL_CN),
        "ant-ling" => Some(&["ANT_LING_API_KEY"]),
        "openai" => Some(&["OPENAI_API_KEY"]),
        "azure" => Some(&["AZURE_OPENAI_API_KEY"]),
        "nvidia" => Some(&["NVIDIA_API_KEY"]),
        "deepseek" => Some(&["DEEPSEEK_API_KEY"]),
        "google" => Some(&["GEMINI_API_KEY"]),
        "google-vertex" => Some(&["GOOGLE_CLOUD_API_KEY"]),
        "groq" => Some(&["GROQ_API_KEY"]),
        "cerebras" => Some(&["CEREBRAS_API_KEY"]),
        "xai" => Some(&["XAI_API_KEY"]),
        "typesafe" => Some(&["TYPESAFE_API_KEY"]),
        "radius" => Some(&["RADIUS_API_KEY"]),
        "openrouter" => Some(&["OPENROUTER_API_KEY"]),
        "vercel-ai-gateway" => Some(&["AI_GATEWAY_API_KEY"]),
        "zai" => Some(&["ZAI_API_KEY"]),
        "zai-coding-cn" => Some(&["ZAI_CODING_CN_API_KEY"]),
        "mistral" => Some(&["MISTRAL_API_KEY"]),
        "minimax" => Some(&["MINIMAX_API_KEY"]),
        "minimax-cn" => Some(&["MINIMAX_CN_API_KEY"]),
        "moonshotai" | "moonshotai-cn" => Some(&["MOONSHOT_API_KEY"]),
        "huggingface" => Some(&["HF_TOKEN"]),
        "fireworks" => Some(&["FIREWORKS_API_KEY"]),
        "together" => Some(&["TOGETHER_API_KEY"]),
        "baseten" => Some(&["BASETEN_API_KEY"]),
        "opencode" | "opencode-go" => Some(&["OPENCODE_API_KEY"]),
        "kimi-coding" => Some(&["KIMI_API_KEY"]),
        "meta" => Some(&["META_API_KEY"]),
        "cloudflare-workers-ai" | "cloudflare-ai-gateway" => Some(&["CLOUDFLARE_API_KEY"]),
        "xiaomi" => Some(&["XIAOMI_API_KEY"]),
        "xiaomi-token-plan-cn" => Some(&["XIAOMI_TOKEN_PLAN_CN_API_KEY"]),
        "xiaomi-token-plan-ams" => Some(&["XIAOMI_TOKEN_PLAN_AMS_API_KEY"]),
        "xiaomi-token-plan-sgp" => Some(&["XIAOMI_TOKEN_PLAN_SGP_API_KEY"]),
        _ => None,
    }
}

/// `getProviderEnvValue`: the scoped env first, then the process environment.
#[must_use]
pub fn get_provider_env_value(name: &str, env: Option<&ProviderEnv>) -> Option<String> {
    if let Some(value) = env
        .and_then(|env| env.get(name))
        .filter(|value| !value.is_empty())
    {
        return Some(value.clone());
    }
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// `findEnvKeys`: the variables that are set, in the provider's declared order.
#[must_use]
pub fn find_env_keys(provider: &str, env: Option<&ProviderEnv>) -> Option<Vec<String>> {
    let variables = get_api_key_env_vars(provider)?;
    let found: Vec<String> = variables
        .iter()
        .filter(|name| get_provider_env_value(name, env).is_some())
        .map(|name| (*name).to_string())
        .collect();
    if found.is_empty() { None } else { Some(found) }
}

/// `hasVertexAdcCredentials`: an explicit credentials file, or the gcloud application-default one.
#[must_use]
pub fn has_vertex_adc_credentials(env: Option<&ProviderEnv>) -> bool {
    if let Some(path) = get_provider_env_value("GOOGLE_APPLICATION_CREDENTIALS", env) {
        return std::path::Path::new(&path).exists();
    }
    let home = std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok());
    let Some(home) = home else {
        return false;
    };
    std::path::Path::new(&home)
        .join(".config")
        .join("gcloud")
        .join("application_default_credentials.json")
        .exists()
}

/// `getEnvApiKey`: the first usable variable's value, or an ambient `<authenticated>` marker.
#[must_use]
pub fn get_env_api_key(provider: &str, env: Option<&ProviderEnv>) -> Option<String> {
    if let Some(keys) = find_env_keys(provider, env) {
        let key = if provider == "anthropic" {
            keys.iter()
                .find(|key| key.as_str() != ANTHROPIC_AUTH_TOKEN_ENV)
        } else {
            keys.first()
        };
        if let Some(key) = key
            && let Some(value) = get_provider_env_value(key, env)
        {
            return Some(value);
        }
    }

    // Vertex AI: an explicit key, or Application Default Credentials with a project and location.
    if provider == "google-vertex" {
        let has_credentials = has_vertex_adc_credentials(env);
        let has_project = get_provider_env_value("GOOGLE_CLOUD_PROJECT", env).is_some()
            || get_provider_env_value("GCLOUD_PROJECT", env).is_some();
        let has_location = get_provider_env_value("GOOGLE_CLOUD_LOCATION", env).is_some();
        if has_credentials && has_project && has_location {
            return Some(AMBIENT_AUTH_MARKER.to_string());
        }
    }

    // Amazon Bedrock's credential chain: profile, IAM keys, bearer token, container or web identity.
    if provider == "amazon-bedrock" {
        let set = |name: &str| get_provider_env_value(name, env).is_some();
        let iam = set("AWS_ACCESS_KEY_ID") && set("AWS_SECRET_ACCESS_KEY");
        if set("AWS_PROFILE")
            || iam
            || set("AWS_BEARER_TOKEN_BEDROCK")
            || set("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")
            || set("AWS_CONTAINER_CREDENTIALS_FULL_URI")
            || set("AWS_WEB_IDENTITY_TOKEN_FILE")
        {
            return Some(AMBIENT_AUTH_MARKER.to_string());
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> ProviderEnv {
        let mut env = ProviderEnv::default();
        for (name, value) in pairs {
            env.insert(*name, (*value).to_string());
        }
        env
    }

    #[test]
    fn the_providers_variables_are_the_originals() {
        assert_eq!(
            get_api_key_env_vars("github-copilot"),
            Some(&["COPILOT_GITHUB_TOKEN"][..])
        );
        assert_eq!(
            get_api_key_env_vars("anthropic"),
            Some(
                &[
                    ANTHROPIC_AUTH_TOKEN_ENV,
                    ANTHROPIC_OAUTH_TOKEN_ENV,
                    ANTHROPIC_API_KEY_ENV
                ][..]
            )
        );
        assert_eq!(get_api_key_env_vars("nope"), None);
    }

    #[test]
    fn find_env_keys_reports_only_set_variables() {
        let scoped = env(&[("OPENROUTER_API_KEY", "k")]);
        assert_eq!(
            find_env_keys("openrouter", Some(&scoped)),
            Some(vec!["OPENROUTER_API_KEY".to_string()])
        );
        assert_eq!(find_env_keys("openrouter", Some(&env(&[]))), None);
    }

    /// Anthropic skips `ANTHROPIC_AUTH_TOKEN`, which travels as a bearer header instead.
    #[test]
    fn the_anthropic_auth_token_is_not_the_api_key() {
        let scoped = env(&[
            ("ANTHROPIC_AUTH_TOKEN", "bearer"),
            ("ANTHROPIC_API_KEY", "key"),
        ]);
        assert_eq!(
            get_env_api_key("anthropic", Some(&scoped)),
            Some("key".to_string())
        );
        assert_eq!(
            find_env_keys("anthropic", Some(&scoped)),
            Some(vec![
                "ANTHROPIC_AUTH_TOKEN".to_string(),
                "ANTHROPIC_API_KEY".to_string()
            ])
        );
    }

    #[test]
    fn bedrock_reports_an_ambient_marker() {
        let scoped = env(&[("AWS_PROFILE", "default")]);
        assert_eq!(
            get_env_api_key("amazon-bedrock", Some(&scoped)),
            Some(AMBIENT_AUTH_MARKER.to_string())
        );
    }
}
