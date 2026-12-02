// Where a Bedrock request goes and how it authenticates: the credential and endpoint sources
// `api/bedrock-converse-stream.ts` reads, plus the two an ambient AWS host sets on the SDK's behalf.
//
// The adapter itself reads six environment values: `AWS_REGION`, `AWS_DEFAULT_REGION`,
// `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_PROFILE` (as the profile to
// prefer), `AWS_BEARER_TOKEN_BEDROCK` and `AWS_BEDROCK_SKIP_AUTH`. Everything else is the SDK's
// default chain, which this module reproduces for the two sources a static-key deployment uses:
//
//   * the shared credentials file (`AWS_SHARED_CREDENTIALS_FILE`, else `~/.aws/credentials`), and
//   * the config file (`AWS_CONFIG_FILE`, else `~/.aws/config`) for a profile's `region`.
//
// The chain continues, in the SDK, into sources this port does not implement, and each is a named
// gap at the point it would be reached (the same shape `google_vertex` uses for ADC):
//
//   * SSO (`sso_start_url`/`sso_session` plus a cached token), which needs the SSO and SSO-OIDC
//     HTTP clients;
//   * assume-role (`role_arn` with `source_profile`, `credential_source` or a web identity token),
//     which needs STS;
//   * `credential_process`, which runs a child process;
//   * IMDS and the container endpoint (`AWS_CONTAINER_CREDENTIALS_*`), which are host services.
//
// A profile that names one of those fails with the SDK's own message rather than silently signing
// with nothing, so an operator sees which source was asked for instead of an auth failure from AWS.
//
// Two more adapter behaviours are transport, not request data, and are therefore absent:
// `resolveHttpProxyUrlForTarget` + `AWS_BEDROCK_FORCE_HTTP1` build a `NodeHttpHandler`, and the
// proxy-aware `credentialDefaultProvider` makes the SDK's own credential clients use it. Both exist
// because the SDK's default handler speaks HTTP/2 and does its own networking; here the caller's
// `HttpClient` owns proxying and protocol, so nothing in this module reads either value.

use dpi_ai_core::BedrockOptions;
use dpi_ai_core::json::OrderedMap;
use dpi_ai_core::model::Model;

use crate::dpi_messages::provider_env_value;

/// A static AWS access key and its optional session token, as SigV4 needs them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credentials {
    /// `AWS_ACCESS_KEY_ID`.
    pub access_key_id: String,
    /// `AWS_SECRET_ACCESS_KEY`.
    pub secret_access_key: String,
    /// `AWS_SESSION_TOKEN`, when the key is temporary.
    pub session_token: Option<String>,
}

/// How a request authenticates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BedrockAuth {
    /// SigV4 with a static key.
    SigV4(Credentials),
    /// `Authorization: Bearer <token>`, which skips signing entirely.
    Bearer(String),
}

/// A resolved endpoint, split the way the transport needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// `"https:"` or `"http:"`, with the colon, as `URL.protocol` reports it.
    pub scheme: String,
    /// The host, without a port.
    pub host: String,
    /// The explicit port, when the URL has one.
    pub port: Option<u16>,
    /// The path prefix the endpoint carries, which the operation path is appended to.
    pub path: String,
}

impl Endpoint {
    /// `new URL(base_url)` for the parts this module needs, or `None` when it is not an absolute URL.
    #[must_use]
    pub fn parse(base_url: &str) -> Option<Self> {
        let (scheme, rest) = base_url.trim().split_once("://")?;
        if scheme.is_empty() {
            return None;
        }
        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        let authority = authority.rsplit('@').next()?;
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !host.ends_with(']') => (host, Some(port.parse::<u16>().ok()?)),
            _ => (authority, None),
        };
        if host.is_empty() {
            return None;
        }
        Some(Self {
            scheme: format!("{scheme}:"),
            host: host.to_string(),
            port,
            path: path.split(['?', '#']).next().unwrap_or("").to_string(),
        })
    }

    /// The `host` header, which carries the port only when the URL names one.
    #[must_use]
    pub fn host_header(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}", self.host),
            None => self.host.clone(),
        }
    }

    /// The default port for the scheme, which a URL without one implies.
    #[must_use]
    pub fn default_port(&self) -> u16 {
        if self.scheme == "http:" { 80 } else { 443 }
    }
}

/// Everything one request needs decided before it is built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientConfig {
    /// Where the endpoint resolves to.
    pub endpoint: Endpoint,
    /// The region the signature's credential scope names.
    pub region: String,
    /// The credentials, or the bearer token that replaces them.
    pub auth: BedrockAuth,
}

impl ClientConfig {
    /// The absolute URL of one operation path, which is the endpoint path plus the operation path.
    ///
    /// The concatenation is unchecked, as the SDK's is: a base URL ending in `/` and an operation
    /// path starting with one produce a double slash, and a recorded request shows it.
    #[must_use]
    pub fn url(&self, operation_path: &str) -> String {
        let default = self.endpoint.default_port();
        let port = match self.endpoint.port {
            Some(port) if port != default => format!(":{port}"),
            _ => String::new(),
        };
        format!(
            "{}//{}{port}{}{operation_path}",
            self.endpoint.scheme, self.endpoint.host, self.endpoint.path
        )
    }

    /// The signing credentials, when the request is signed at all.
    #[must_use]
    pub fn credentials(&self) -> Option<&Credentials> {
        match &self.auth {
            BedrockAuth::SigV4(credentials) => Some(credentials),
            BedrockAuth::Bearer(_) => None,
        }
    }
}

/// `stream`'s client configuration: endpoint, region and auth, from the model and the options.
///
/// The order of the branches is the original's, and it is load-bearing: an inference-profile ARN's
/// region beats everything, a configured region beats a regional base URL, and a standard base URL is
/// only pinned when nothing else could override it.
pub fn resolve_config(
    model: &Model,
    options: Option<&BedrockOptions>,
) -> Result<ClientConfig, String> {
    let env = options.and_then(|options| options.env.as_ref());
    let configured_region = configured_region(options);
    let ambient_profile = std::env::var("AWS_PROFILE")
        .ok()
        .filter(|value| !value.is_empty());
    let endpoint_region = standard_endpoint_region(&model.base_url);
    let use_explicit_endpoint = should_use_explicit_endpoint(
        &model.base_url,
        configured_region.as_deref(),
        ambient_profile.is_some(),
    );

    let region = match arn_region(&model.id) {
        Some(region) => Some(region),
        None => match configured_region {
            Some(region) => Some(region),
            None if use_explicit_endpoint => endpoint_region.clone(),
            None if ambient_profile.is_none() => Some("us-east-1".to_string()),
            // With an ambient profile and no region anywhere else, the SDK reads the profile's
            // `region` from the config file.
            None => profile_region(ambient_profile.as_deref()),
        },
    };
    let region = region.ok_or_else(|| "Region is missing".to_string())?;

    let endpoint_url = if use_explicit_endpoint {
        model.base_url.clone()
    } else {
        format!("https://bedrock-runtime.{region}.amazonaws.com")
    };
    let endpoint = Endpoint::parse(&endpoint_url)
        .ok_or_else(|| format!("Bedrock endpoint is not a URL: {endpoint_url}"))?;

    let skip_auth = provider_env_value("AWS_BEDROCK_SKIP_AUTH", env).as_deref() == Some("1");
    let bearer_token = options
        .and_then(|options| options.bearer_token.clone())
        .or_else(|| options.and_then(|options| options.api_key.clone()))
        .or_else(|| provider_env_value("AWS_BEARER_TOKEN_BEDROCK", env))
        .filter(|token| !token.is_empty());
    if let Some(token) = bearer_token.filter(|_| !skip_auth) {
        return Ok(ClientConfig {
            endpoint,
            region,
            auth: BedrockAuth::Bearer(token),
        });
    }

    let configured_profile = options
        .and_then(|options| options.profile.clone())
        .filter(|profile| !profile.is_empty())
        .or_else(|| {
            options
                .and_then(|options| options.env.as_ref())
                .and_then(|env| env.get("AWS_PROFILE").cloned())
                .filter(|profile| !profile.is_empty())
        });

    let credentials = if skip_auth {
        Credentials {
            access_key_id: "dummy-access-key".to_string(),
            secret_access_key: "dummy-secret-key".to_string(),
            session_token: None,
        }
    } else if let Some(profile) = configured_profile.as_deref() {
        // A profile configured through dpi's auth flow wins over ambient keys, which is why the
        // adapter leaves `config.credentials` unset in that case.
        profile_credentials(profile)?
    } else if let Some(credentials) = environment_credentials(env) {
        credentials
    } else if let Some(profile) = ambient_profile {
        profile_credentials(&profile)?
    } else if let Some(credentials) = shared_file_credentials("default")? {
        credentials
    } else {
        return Err("Could not load credentials from any providers".to_string());
    };

    Ok(ClientConfig {
        endpoint,
        region,
        auth: BedrockAuth::SigV4(credentials),
    })
}

/// `getConfiguredBedrockRegion`: the option, then `AWS_REGION`, then `AWS_DEFAULT_REGION`.
fn configured_region(options: Option<&BedrockOptions>) -> Option<String> {
    let env = options.and_then(|options| options.env.as_ref());
    options
        .and_then(|options| options.region.clone())
        .filter(|region| !region.is_empty())
        .or_else(|| provider_env_value("AWS_REGION", env))
        .or_else(|| provider_env_value("AWS_DEFAULT_REGION", env))
}

/// `getStandardBedrockEndpointRegion`: the region a `bedrock-runtime` hostname names.
///
/// `bedrock-runtime(-fips)?.<region>.amazonaws.com(.cn)?`, so a VPC or gateway endpoint is not a
/// regional one and its hostname says nothing about the region.
#[must_use]
pub fn standard_endpoint_region(base_url: &str) -> Option<String> {
    let endpoint = Endpoint::parse(base_url)?;
    let host = endpoint.host.to_lowercase();
    let rest = host.strip_prefix("bedrock-runtime")?;
    let rest = rest.strip_prefix("-fips").unwrap_or(rest);
    let rest = rest.strip_prefix('.')?;
    let region = rest
        .strip_suffix(".amazonaws.com.cn")
        .or_else(|| rest.strip_suffix(".amazonaws.com"))?;
    if region.is_empty()
        || !region.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
    {
        return None;
    }
    Some(region.to_string())
}

/// `shouldUseExplicitBedrockEndpoint`: pin a non-standard endpoint always, a standard one only when
/// no region and no profile could redirect it.
fn should_use_explicit_endpoint(
    base_url: &str,
    configured_region: Option<&str>,
    has_ambient_profile: bool,
) -> bool {
    if standard_endpoint_region(base_url).is_none() {
        return true;
    }
    configured_region.is_none() && !has_ambient_profile
}

/// The region in an inference-profile ARN, which beats a region configured for other services.
///
/// `^arn:aws(-[a-z0-9-]+)?:bedrock:([a-z0-9-]+):`.
fn arn_region(model_id: &str) -> Option<String> {
    let rest = model_id.strip_prefix("arn:aws")?;
    let rest = if let Some(rest) = rest.strip_prefix(':') {
        rest
    } else {
        let without_partition = rest.strip_prefix('-')?;
        let (_, rest) = without_partition.split_once(':')?;
        rest
    };
    let (service, rest) = rest.split_once(':')?;
    if service != "bedrock" {
        return None;
    }
    let (region, _) = rest.split_once(':')?;
    if region.is_empty() {
        return None;
    }
    Some(region.to_string())
}

/// `getConfiguredBedrockCredentials`: the static keys in the environment, when both are present.
fn environment_credentials(env: Option<&OrderedMap<String>>) -> Option<Credentials> {
    let access_key_id = provider_env_value("AWS_ACCESS_KEY_ID", env)?;
    let secret_access_key = provider_env_value("AWS_SECRET_ACCESS_KEY", env)?;
    Some(Credentials {
        access_key_id,
        secret_access_key,
        session_token: provider_env_value("AWS_SESSION_TOKEN", env),
    })
}

/// A profile's static keys from the shared credentials file, else its `region`-only config entry.
///
/// `source` is what the profile uses instead of static keys, when it does; that is the SDK chain this
/// port does not implement, so the failure names it.
fn profile_credentials(profile: &str) -> Result<Credentials, String> {
    match shared_file_credentials(profile)? {
        Some(credentials) => Ok(credentials),
        None => {
            let unsupported = profile_alternative_source(profile);
            Err(match unsupported {
                Some(source) => format!(
                    "Could not resolve credentials using profile: [{profile}] in configuration/credentials file(s): {source} is not implemented by this port."
                ),
                None => format!(
                    "Could not resolve credentials using profile: [{profile}] in configuration/credentials file(s)."
                ),
            })
        }
    }
}

/// The static keys of one profile in the shared credentials file.
fn shared_file_credentials(profile: &str) -> Result<Option<Credentials>, String> {
    let Some(path) = credentials_file() else {
        return Ok(None);
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    let Some(section) = parse_ini(&text)
        .into_iter()
        .find(|section| section.name == profile)
    else {
        return Ok(None);
    };
    let value = |key: &str| {
        section
            .entries
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value.clone())
    };
    match (value("aws_access_key_id"), value("aws_secret_access_key")) {
        (Some(access_key_id), Some(secret_access_key)) => Ok(Some(Credentials {
            access_key_id,
            secret_access_key,
            session_token: value("aws_session_token"),
        })),
        _ => Ok(None),
    }
}

/// A profile's `region` from the config file, which the SDK falls back to when nothing else sets one.
fn profile_region(profile: Option<&str>) -> Option<String> {
    let profile = profile
        .map(str::to_string)
        .or_else(|| {
            std::env::var("AWS_DEFAULT_PROFILE")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "default".to_string());
    let path = config_file()?;
    let text = std::fs::read_to_string(path).ok()?;
    let wanted = if profile == "default" {
        "default".to_string()
    } else {
        format!("profile {profile}")
    };
    let section = parse_ini(&text)
        .into_iter()
        .find(|section| section.name == wanted)?;
    section
        .entries
        .iter()
        .find(|(key, _)| key == "region")
        .map(|(_, value)| value.clone())
}

/// Which unsupported credential source a profile names, if any.
///
/// The config file is searched first, because `role_arn` lives there and `credential_process` usually
/// does too; the shared credentials file is searched second. Keys are checked in the order the SDK
/// tests them (`sso`, then assume-role, then process), except that all of them are reported the same
/// way.
fn profile_alternative_source(profile: &str) -> Option<&'static str> {
    let wanted_config = if profile == "default" {
        "default".to_string()
    } else {
        format!("profile {profile}")
    };
    let entries: Vec<(String, String)> = [config_file(), credentials_file()]
        .into_iter()
        .flatten()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .flat_map(|text| parse_ini(&text))
        .filter(|section| section.name == wanted_config || section.name == profile)
        .flat_map(|section| section.entries)
        .collect();
    let has = |key: &str| entries.iter().any(|(candidate, _)| candidate == key);
    if has("sso_start_url") || has("sso_session") || has("sso_account_id") {
        return Some("SSO");
    }
    if has("role_arn") || has("source_profile") || has("credential_source") {
        return Some("assume-role");
    }
    if has("credential_process") {
        return Some("credential_process");
    }
    if has("web_identity_token_file") {
        return Some("web identity federation");
    }
    None
}

/// `~/.aws/credentials`, or the file `AWS_SHARED_CREDENTIALS_FILE` names.
fn credentials_file() -> Option<std::path::PathBuf> {
    match std::env::var("AWS_SHARED_CREDENTIALS_FILE") {
        Ok(path) if !path.is_empty() => Some(std::path::PathBuf::from(path)),
        _ => home_dir().map(|home| home.join(".aws").join("credentials")),
    }
}

/// `~/.aws/config`, or the file `AWS_CONFIG_FILE` names.
fn config_file() -> Option<std::path::PathBuf> {
    match std::env::var("AWS_CONFIG_FILE") {
        Ok(path) if !path.is_empty() => Some(std::path::PathBuf::from(path)),
        _ => home_dir().map(|home| home.join(".aws").join("config")),
    }
}

/// `os.homedir()`: `HOME`, then `USERPROFILE` on Windows.
fn home_dir() -> Option<std::path::PathBuf> {
    std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|home| !home.is_empty())
        })
        .map(std::path::PathBuf::from)
}

/// One INI section: its header name and its `key = value` pairs.
struct IniSection {
    name: String,
    entries: Vec<(String, String)>,
}

/// The subset of the SDK's INI parser that credential and config files use.
///
/// Sections are `[name]`; entries are `key = value`; `#` and `;` start a comment. An indented line
/// belongs to a nested sub-settings block, and so does a `key =` line with no value: both are skipped,
/// which is what keeps a sub-setting from being read as a credential.
fn parse_ini(text: &str) -> Vec<IniSection> {
    let mut sections: Vec<IniSection> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        if let Some(name) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            sections.push(IniSection {
                name: name.trim().to_string(),
                entries: Vec::new(),
            });
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        // `key =` with nothing after it opens a nested block (`s3 =` and its indented settings), which
        // the SDK's parser treats as a sub-section rather than as an empty value.
        if value.trim().is_empty() {
            continue;
        }
        if let Some(section) = sections.last_mut() {
            section
                .entries
                .push((key.trim().to_string(), value.trim().to_string()));
        }
    }
    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_standard_endpoint_names_its_region() {
        assert_eq!(
            standard_endpoint_region("https://bedrock-runtime.us-east-1.amazonaws.com"),
            Some("us-east-1".to_string())
        );
        assert_eq!(
            standard_endpoint_region("https://bedrock-runtime-fips.eu-central-1.amazonaws.com"),
            Some("eu-central-1".to_string())
        );
        assert_eq!(
            standard_endpoint_region("https://bedrock-runtime.cn-north-1.amazonaws.com.cn"),
            Some("cn-north-1".to_string())
        );
        assert_eq!(
            standard_endpoint_region("https://bedrock-vpc.example.com"),
            None
        );
        assert_eq!(standard_endpoint_region("not a url"), None);
    }

    #[test]
    fn an_arn_names_its_region() {
        assert_eq!(
            arn_region("arn:aws:bedrock:us-west-2:123456789012:application-inference-profile/abc"),
            Some("us-west-2".to_string())
        );
        assert_eq!(
            arn_region(
                "arn:aws-us-gov:bedrock:us-gov-west-1:123456789012:application-inference-profile/abc"
            ),
            Some("us-gov-west-1".to_string())
        );
        assert_eq!(arn_region("us.anthropic.claude-sonnet-4-5"), None);
        assert_eq!(arn_region("arn:aws:s3:us-east-1:1:bucket"), None);
    }

    #[test]
    fn a_standard_endpoint_is_pinned_only_when_nothing_else_decides() {
        let standard = "https://bedrock-runtime.eu-central-1.amazonaws.com";
        assert!(should_use_explicit_endpoint(standard, None, false));
        assert!(!should_use_explicit_endpoint(
            standard,
            Some("us-east-2"),
            false
        ));
        assert!(!should_use_explicit_endpoint(standard, None, true));
        assert!(should_use_explicit_endpoint(
            "https://gw.example.com",
            Some("us-east-2"),
            true
        ));
    }

    #[test]
    fn the_url_joins_the_endpoint_path_and_the_operation_path() {
        let endpoint =
            Endpoint::parse("https://bedrock-runtime.us-east-1.amazonaws.com").expect("url");
        let config = ClientConfig {
            endpoint,
            region: "us-east-1".to_string(),
            auth: BedrockAuth::Bearer("token".to_string()),
        };
        assert_eq!(
            config.url("/model/m/converse-stream"),
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/m/converse-stream"
        );

        // A base URL with a trailing slash produces the double slash the SDK produces.
        let endpoint = Endpoint::parse("https://gateway.example.com/bedrock/").expect("url");
        let config = ClientConfig {
            endpoint,
            region: "us-east-1".to_string(),
            auth: BedrockAuth::Bearer("token".to_string()),
        };
        assert_eq!(
            config.url("/model/m/converse-stream"),
            "https://gateway.example.com/bedrock//model/m/converse-stream"
        );

        // An explicit port is written in the URL and in the host header; a default one is not.
        let endpoint = Endpoint::parse("http://127.0.0.1:8080/base/").expect("url");
        assert_eq!(endpoint.host_header(), "127.0.0.1:8080");
        assert_eq!(endpoint.default_port(), 80);
    }

    #[test]
    fn the_ini_parser_reads_sections_and_skips_comments_and_nested_settings() {
        let sections = parse_ini(
            "[default]\naws_access_key_id = AKIA\n# comment\naws_secret_access_key=secret\n\n[profile work]\nregion = eu-west-1\ns3 =\n  max_concurrent_requests = 10\n",
        );
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].name, "default");
        assert_eq!(
            sections[0].entries,
            vec![
                ("aws_access_key_id".to_string(), "AKIA".to_string()),
                ("aws_secret_access_key".to_string(), "secret".to_string())
            ]
        );
        assert_eq!(sections[1].name, "profile work");
        assert_eq!(
            sections[1].entries,
            vec![("region".to_string(), "eu-west-1".to_string())]
        );
    }
}
