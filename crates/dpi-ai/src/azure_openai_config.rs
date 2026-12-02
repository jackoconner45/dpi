// The Azure endpoint rules: `api/azure-openai-config.ts`.
//
// An Azure model ships without a `baseUrl`, because one resource is one user. Every request
// therefore resolves its endpoint from, in order: the caller's explicit `azure_base_url`, the
// `AZURE_OPENAI_BASE_URL` provider env value, a URL built from `azure_resource_name`, then the
// model's own `baseUrl`. When none is present the original throws a message naming all four, and
// the port reproduces that message verbatim because a caller reads it to fix their configuration.
//
// The normalisation step is the subtle part. Azure hosts (`*.openai.azure.com`,
// `*.cognitiveservices.azure.com`, `*.ai.azure.com`) whose path is empty, `/`, `/openai` or a stray
// `/openai/v1/responses` are rewritten to `/openai/v1`, because the SDK appends
// `/deployments/<model>/...` and `?api-version=` itself. Any other path is left alone: a caller
// behind a gateway or a proxy path must not have it rewritten.

use std::collections::HashMap;

/// `DEFAULT_AZURE_API_VERSION`.
const DEFAULT_AZURE_API_VERSION: &str = "v1";

/// The four endpoint fields an Azure caller may set, plus the provider env the original reads.
#[derive(Default)]
pub struct AzureEndpointOptions<'a> {
    /// `azureApiVersion`.
    pub azure_api_version: Option<&'a str>,
    /// `azureResourceName`.
    pub azure_resource_name: Option<&'a str>,
    /// `azureBaseUrl`.
    pub azure_base_url: Option<&'a str>,
    /// `azureDeploymentName`.
    pub azure_deployment_name: Option<&'a str>,
    /// `AZURE_OPENAI_DEPLOYMENT_NAME_MAP`, as `model=deployment,model2=deployment2`.
    pub deployment_name_map: Option<&'a str>,
    /// `AZURE_OPENAI_BASE_URL`.
    pub base_url_env: Option<&'a str>,
    /// `AZURE_OPENAI_RESOURCE_NAME`.
    pub resource_name_env: Option<&'a str>,
    /// `AZURE_OPENAI_API_VERSION`.
    pub api_version_env: Option<&'a str>,
}

/// The endpoint a request goes to.
pub struct AzureConfig {
    /// The normalised base URL, with no trailing slash.
    pub base_url: String,
    /// The API version the SDK appends.
    pub api_version: String,
}

/// `parseDeploymentNameMap`: `"a=x,b=y"` as a map, skipping entries without both halves.
fn parse_deployment_name_map(value: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for entry in value.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        // `split("=", 2)` in JavaScript keeps at most two parts and **discards the rest**, so
        // `"x=y=z"` maps `x` to `"y"` - not to `"y=z"`. `splitn` would keep everything after the
        // first separator, which is the opposite; measured against the original.
        let mut halves = trimmed.split('=');
        let model_id = halves.next().unwrap_or("").trim();
        let deployment = halves.next().unwrap_or("").trim();
        if model_id.is_empty() || deployment.is_empty() {
            continue;
        }
        map.insert(model_id.to_string(), deployment.to_string());
    }
    map
}

/// `resolveDeploymentName`: the caller's name, else the env-map entry, else the model id.
pub fn resolve_deployment_name(model_id: &str, options: &AzureEndpointOptions<'_>) -> String {
    if let Some(name) = options.azure_deployment_name {
        return name.to_string();
    }
    let mapped = options
        .deployment_name_map
        .map(parse_deployment_name_map)
        .and_then(|map| map.get(model_id).cloned());
    mapped.unwrap_or_else(|| model_id.to_string())
}

/// Whether `hostname` is one of the three Azure host suffixes the original rewrites.
fn is_azure_host(hostname: &str) -> bool {
    hostname.ends_with(".openai.azure.com")
        || hostname.ends_with(".cognitiveservices.azure.com")
        || hostname.ends_with(".ai.azure.com")
}

/// `normalizeAzureBaseUrl`: trim, validate, and rewrite an Azure host's default path to `/openai/v1`.
pub fn normalize_azure_base_url(base_url: &str) -> Result<String, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    // The original uses `new URL()`, which requires a scheme and a host. Reproducing that check
    // without a URL parser: a scheme, then `://`, then a non-empty authority.
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| format!("Invalid Azure OpenAI base URL: {base_url}"))?;
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
    {
        return Err(format!("Invalid Azure OpenAI base URL: {base_url}"));
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(format!("Invalid Azure OpenAI base URL: {base_url}"));
    }
    let hostname = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
        .split(':')
        .next()
        .unwrap_or(authority)
        .to_ascii_lowercase();

    let path_and_more = &rest[authority_end..];
    let path_end = path_and_more
        .find(['?', '#'])
        .unwrap_or(path_and_more.len());
    let path = path_and_more[..path_end].trim_end_matches('/');

    if is_azure_host(&hostname)
        && (path.is_empty() || path == "/" || path == "/openai" || path == "/openai/v1/responses")
    {
        return Ok(format!("{scheme}://{authority}/openai/v1"));
    }
    Ok(trimmed.to_string())
}

/// `buildDefaultBaseUrl`.
fn build_default_base_url(resource_name: &str) -> String {
    format!("https://{resource_name}.openai.azure.com/openai/v1")
}

/// `resolveAzureBaseUrl`: the caller's URL, the env URL, a resource-derived URL, then the model's.
pub fn resolve_azure_base_url(
    model_base_url: Option<&str>,
    options: &AzureEndpointOptions<'_>,
) -> Result<String, String> {
    let explicit = options
        .azure_base_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            options
                .base_url_env
                .map(str::trim)
                .filter(|value| !value.is_empty())
        });
    let resource_name = options
        .azure_resource_name
        .or(options.resource_name_env)
        .filter(|value| !value.is_empty());

    let resolved = if let Some(url) = explicit {
        Some(url.to_string())
    } else if let Some(name) = resource_name {
        Some(build_default_base_url(name))
    } else {
        model_base_url.map(str::to_string)
    };

    match resolved {
        Some(url) => normalize_azure_base_url(&url),
        None => Err(
            "Azure OpenAI base URL is required. Set AZURE_OPENAI_BASE_URL or \
             AZURE_OPENAI_RESOURCE_NAME, or pass azureBaseUrl, azureResourceName, or model.baseUrl."
                .to_string(),
        ),
    }
}

/// `resolveAzureConfig`: the endpoint and the API version in one call.
pub fn resolve_azure_config(
    model_base_url: Option<&str>,
    options: &AzureEndpointOptions<'_>,
) -> Result<AzureConfig, String> {
    Ok(AzureConfig {
        base_url: resolve_azure_base_url(model_base_url, options)?,
        api_version: options
            .azure_api_version
            .or(options.api_version_env)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_AZURE_API_VERSION)
            .to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options<'a>() -> AzureEndpointOptions<'a> {
        AzureEndpointOptions::default()
    }

    #[test]
    fn a_resource_name_builds_the_default_url() {
        let mut opts = options();
        opts.azure_resource_name = Some("myres");
        assert_eq!(
            resolve_azure_base_url(None, &opts).expect("resolves"),
            "https://myres.openai.azure.com/openai/v1"
        );
    }

    #[test]
    fn an_explicit_url_wins_over_the_resource_name() {
        let mut opts = options();
        opts.azure_base_url = Some("https://direct.example/openai/v1");
        opts.azure_resource_name = Some("ignored");
        assert_eq!(
            resolve_azure_base_url(None, &opts).expect("resolves"),
            "https://direct.example/openai/v1"
        );
    }

    #[test]
    fn an_azure_host_with_a_default_path_is_rewritten() {
        for input in [
            "https://res.openai.azure.com",
            "https://res.openai.azure.com/",
            "https://res.openai.azure.com/openai",
            "https://res.openai.azure.com/openai/v1/responses",
        ] {
            assert_eq!(
                normalize_azure_base_url(input).expect("valid"),
                "https://res.openai.azure.com/openai/v1",
                "input {input}"
            );
        }
    }

    #[test]
    fn a_non_default_path_or_host_is_left_alone() {
        // A proxy path must survive: the caller chose it deliberately.
        assert_eq!(
            normalize_azure_base_url("https://gateway.example/azure/v1").expect("valid"),
            "https://gateway.example/azure/v1"
        );
        assert_eq!(
            normalize_azure_base_url("https://res.openai.azure.com/custom/path").expect("valid"),
            "https://res.openai.azure.com/custom/path"
        );
    }

    #[test]
    fn a_missing_url_reports_all_four_ways_to_set_one() {
        let error = resolve_azure_base_url(None, &options()).expect_err("refuses");
        for expected in [
            "AZURE_OPENAI_BASE_URL",
            "AZURE_OPENAI_RESOURCE_NAME",
            "azureBaseUrl",
            "azureResourceName",
            "model.baseUrl",
        ] {
            assert!(error.contains(expected), "missing {expected} in {error}");
        }
    }

    #[test]
    fn the_model_url_is_the_last_resort() {
        assert_eq!(
            resolve_azure_base_url(Some("https://model.example/openai/v1"), &options())
                .expect("resolves"),
            "https://model.example/openai/v1"
        );
    }

    #[test]
    fn a_deployment_map_is_parsed_and_only_matching_entries_count() {
        let mut opts = options();
        opts.deployment_name_map = Some(" gpt-5 = dep-five , broken, x=y=z ");
        assert_eq!(resolve_deployment_name("gpt-5", &opts), "dep-five");
        // JavaScript's `split("=", 2)` discards everything after the second part, so `x` maps to
        // `y` and not `y=z`. Measured against the original.
        assert_eq!(resolve_deployment_name("x", &opts), "y");
        // No entry, so the model id is the deployment name.
        assert_eq!(resolve_deployment_name("other", &opts), "other");
    }

    #[test]
    fn an_explicit_deployment_name_beats_the_map() {
        let mut opts = options();
        opts.azure_deployment_name = Some("explicit");
        opts.deployment_name_map = Some("gpt-5=mapped");
        assert_eq!(resolve_deployment_name("gpt-5", &opts), "explicit");
    }

    #[test]
    fn the_api_version_defaults_to_v1() {
        assert_eq!(
            resolve_azure_config(Some("https://a.example/openai/v1"), &options())
                .expect("resolves")
                .api_version,
            "v1"
        );
        let mut opts = options();
        opts.api_version_env = Some("2024-10-21");
        assert_eq!(
            resolve_azure_config(Some("https://a.example/openai/v1"), &opts)
                .expect("resolves")
                .api_version,
            "2024-10-21"
        );
    }
}
