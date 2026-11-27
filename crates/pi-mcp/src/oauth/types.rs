// OAuth wire types and their validation, from `oauth/types.ts`.
//
// Servers supply these documents, so every field is checked here rather than trusted: a
// `file:` authorization endpoint would launch a local program when the caller opens it, so only
// `http:` and `https:` URLs pass. The parsers keep unknown fields (`compact({...input})` in the
// original spreads the whole object), because an authorization server may send more than this crate
// reads and a caller may want it.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use url::Url;

use crate::error::OAuthError;

/// A protected resource's metadata document (RFC 9728).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OAuthProtectedResourceMetadata {
    pub resource: String,
    pub authorization_servers: Option<Vec<String>>,
    pub scopes_supported: Option<Vec<String>>,
    pub extra: Map<String, Value>,
}

/// An authorization server's metadata document (RFC 8414 or OpenID Connect discovery).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuthorizationServerMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub scopes_supported: Option<Vec<String>>,
    pub response_types_supported: Vec<String>,
    pub grant_types_supported: Option<Vec<String>>,
    pub token_endpoint_auth_methods_supported: Option<Vec<String>>,
    pub code_challenge_methods_supported: Option<Vec<String>>,
    pub client_id_metadata_document_supported: bool,
    /// Whether authorization responses carry an `iss` parameter (RFC 9207).
    pub authorization_response_iss_parameter_supported: bool,
    pub extra: Map<String, Value>,
}

/// A token response.
#[derive(Clone, Debug, PartialEq)]
pub struct OAuthTokens {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: Option<f64>,
    pub scope: Option<String>,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub extra: Map<String, Value>,
}

/// A dynamically registered client.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OAuthClientInformationFull {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub client_id_issued_at: Option<f64>,
    pub client_secret_expires_at: Option<f64>,
    pub redirect_uris: Vec<String>,
    /// The rest of the registration response, including `token_endpoint_auth_method`.
    pub extra: Map<String, Value>,
}

impl OAuthClientInformationFull {
    /// `token_endpoint_auth_method`, which selects how the client authenticates at the token endpoint.
    pub fn token_endpoint_auth_method(&self) -> Option<&str> {
        self.extra
            .get("token_endpoint_auth_method")
            .and_then(Value::as_str)
    }

    /// The information as JSON, for storage.
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("client_id".into(), self.client_id.clone().into());
        if let Some(secret) = &self.client_secret {
            object.insert("client_secret".into(), secret.clone().into());
        }
        if let Some(issued) = self.client_id_issued_at {
            object.insert("client_id_issued_at".into(), Value::from(issued));
        }
        if let Some(expires) = self.client_secret_expires_at {
            object.insert("client_secret_expires_at".into(), Value::from(expires));
        }
        object.insert(
            "redirect_uris".into(),
            Value::Array(
                self.redirect_uris
                    .iter()
                    .map(|uri| Value::String(uri.clone()))
                    .collect(),
            ),
        );
        for (key, value) in &self.extra {
            object.entry(key.clone()).or_insert_with(|| value.clone());
        }
        Value::Object(object)
    }
}

/// A client registration request's metadata.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OAuthClientMetadata {
    pub redirect_uris: Vec<String>,
    pub token_endpoint_auth_method: Option<String>,
    pub grant_types: Option<Vec<String>>,
    pub response_types: Option<Vec<String>>,
    pub application_type: Option<String>,
    pub client_name: Option<String>,
    pub scope: Option<String>,
    pub extra: BTreeMap<String, Value>,
}

impl OAuthClientMetadata {
    /// The metadata as a JSON object in the original's key order, with the OpenID Connect
    /// `application_type` filled in when it is absent (MCP SEP-837).
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "redirect_uris".into(),
            Value::Array(
                self.redirect_uris
                    .iter()
                    .map(|uri| Value::String(uri.clone()))
                    .collect(),
            ),
        );
        if let Some(method) = &self.token_endpoint_auth_method {
            object.insert("token_endpoint_auth_method".into(), method.clone().into());
        }
        if let Some(types) = &self.grant_types {
            object.insert(
                "grant_types".into(),
                Value::Array(types.iter().map(|item| item.clone().into()).collect()),
            );
        }
        if let Some(types) = &self.response_types {
            object.insert(
                "response_types".into(),
                Value::Array(types.iter().map(|item| item.clone().into()).collect()),
            );
        }
        let application_type = self
            .application_type
            .clone()
            .unwrap_or_else(|| application_type(&self.redirect_uris).to_string());
        object.insert("application_type".into(), application_type.into());
        if let Some(name) = &self.client_name {
            object.insert("client_name".into(), name.clone().into());
        }
        if let Some(scope) = &self.scope {
            object.insert("scope".into(), scope.clone().into());
        }
        for (key, value) in &self.extra {
            object.entry(key.clone()).or_insert_with(|| value.clone());
        }
        Value::Object(object)
    }
}

/// An `WWW-Authenticate` challenge's OAuth parameters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OAuthChallenge {
    pub resource_metadata_url: Option<Url>,
    pub scope: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

/// A discovered authorization server.
#[derive(Clone, Debug, PartialEq)]
pub struct OAuthServerInfo {
    pub authorization_server_url: String,
    pub authorization_server_metadata: Option<AuthorizationServerMetadata>,
    pub resource_metadata: Option<OAuthProtectedResourceMetadata>,
}

/// What a flow discovered, kept so a later flow can skip discovery.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OAuthDiscoveryState {
    pub authorization_server_url: String,
    pub authorization_server_metadata: Option<AuthorizationServerMetadata>,
    pub resource_metadata: Option<OAuthProtectedResourceMetadata>,
    pub resource_metadata_url: Option<String>,
}

/// Whether a URL is `http:` or `https:`.
pub fn is_http_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// The OpenID Connect `application_type` for `redirect_uris` (MCP SEP-837): loopback hosts and custom
/// schemes are `native`, anything else `web`.
fn application_type(redirect_uris: &[String]) -> &'static str {
    let native = redirect_uris.iter().any(|uri| match Url::parse(uri) {
        Ok(url) => !is_http_url(&url) || is_loopback_host(&host_name(&url)),
        Err(_) => false,
    });
    if native { "native" } else { "web" }
}

/// A host that means "this machine": loopback names and addresses.
pub(crate) fn is_loopback_host(hostname: &str) -> bool {
    matches!(hostname, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

/// `URL.hostname`, keeping IPv6 brackets.
pub(crate) fn host_name(url: &Url) -> String {
    match url.host() {
        Some(url::Host::Ipv6(address)) => format!("[{address}]"),
        Some(host) => host.to_string(),
        None => String::new(),
    }
}

fn required_string(value: Option<&Value>, name: &str) -> Result<String, OAuthError> {
    match value.and_then(Value::as_str) {
        Some(text) if !text.is_empty() => Ok(text.to_string()),
        _ => Err(invalid(name)),
    }
}

fn invalid(name: &str) -> OAuthError {
    OAuthError::Response {
        code: "invalid_metadata".into(),
        message: format!("Invalid {name}"),
        error_uri: None,
    }
}

/// Treats `null` and `""` as absent: servers send them for fields they have no value for.
fn absent(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        _ => false,
    }
}

fn optional_string(value: Option<&Value>, name: &str) -> Result<Option<String>, OAuthError> {
    if absent(value) {
        return Ok(None);
    }
    required_string(value, name).map(Some)
}

fn optional_strings(value: Option<&Value>, name: &str) -> Result<Option<Vec<String>>, OAuthError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut strings = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(text) => strings.push(text.to_string()),
                    None => return Err(invalid(name)),
                }
            }
            Ok(Some(strings))
        }
        Some(_) => Err(invalid(name)),
    }
}

/// Accept only `http:`/`https:` URLs, because the authorization endpoint is opened with the platform
/// URL handler and a `file:` URL would launch a local program.
fn safe_url(value: Option<&Value>, name: &str) -> Result<String, OAuthError> {
    let text = required_string(value, name)?;
    match Url::parse(&text) {
        Ok(url) if is_http_url(&url) => Ok(text),
        _ => Err(invalid(name)),
    }
}

fn optional_url(value: Option<&Value>, name: &str) -> Result<Option<String>, OAuthError> {
    if absent(value) {
        return Ok(None);
    }
    safe_url(value, name).map(Some)
}

fn object<'a>(value: &'a Value, name: &str) -> Result<&'a Map<String, Value>, OAuthError> {
    value.as_object().ok_or_else(|| invalid(name))
}

fn remaining(object: &Map<String, Value>, known: &[&str]) -> Map<String, Value> {
    let mut extra = object.clone();
    for key in known {
        extra.remove(*key);
    }
    extra
}

/// Parse a protected-resource metadata document.
pub fn parse_protected_resource_metadata(
    value: &Value,
) -> Result<OAuthProtectedResourceMetadata, OAuthError> {
    let input = object(value, "OAuth protected resource metadata")?;
    let resource = safe_url(
        input.get("resource"),
        "OAuth protected resource metadata resource",
    )?;
    let authorization_servers =
        match optional_strings(input.get("authorization_servers"), "authorization_servers")? {
            None => None,
            Some(servers) => {
                let mut checked = Vec::with_capacity(servers.len());
                for server in servers {
                    checked.push(safe_url(
                        Some(&Value::String(server)),
                        "authorization server URL",
                    )?);
                }
                Some(checked)
            }
        };
    let scopes_supported = optional_strings(input.get("scopes_supported"), "scopes_supported")?;
    Ok(OAuthProtectedResourceMetadata {
        resource,
        authorization_servers,
        scopes_supported,
        extra: remaining(
            input,
            &["resource", "authorization_servers", "scopes_supported"],
        ),
    })
}

/// Parse an authorization server metadata document.
pub fn parse_authorization_server_metadata(
    value: &Value,
) -> Result<AuthorizationServerMetadata, OAuthError> {
    let input = object(value, "authorization server metadata")?;
    let response_types = optional_strings(
        input.get("response_types_supported"),
        "response_types_supported",
    )?
    .ok_or_else(|| invalid("response_types_supported"))?;
    Ok(AuthorizationServerMetadata {
        issuer: safe_url(input.get("issuer"), "authorization server issuer")?,
        authorization_endpoint: safe_url(
            input.get("authorization_endpoint"),
            "authorization endpoint",
        )?,
        token_endpoint: safe_url(input.get("token_endpoint"), "token endpoint")?,
        registration_endpoint: optional_url(
            input.get("registration_endpoint"),
            "registration endpoint",
        )?,
        scopes_supported: optional_strings(input.get("scopes_supported"), "scopes_supported")?,
        response_types_supported: response_types,
        grant_types_supported: optional_strings(
            input.get("grant_types_supported"),
            "grant_types_supported",
        )?,
        token_endpoint_auth_methods_supported: optional_strings(
            input.get("token_endpoint_auth_methods_supported"),
            "token_endpoint_auth_methods_supported",
        )?,
        code_challenge_methods_supported: optional_strings(
            input.get("code_challenge_methods_supported"),
            "code_challenge_methods_supported",
        )?,
        client_id_metadata_document_supported: input
            .get("client_id_metadata_document_supported")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        authorization_response_iss_parameter_supported: input
            .get("authorization_response_iss_parameter_supported")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        extra: remaining(
            input,
            &[
                "issuer",
                "authorization_endpoint",
                "token_endpoint",
                "registration_endpoint",
                "scopes_supported",
                "response_types_supported",
                "grant_types_supported",
                "token_endpoint_auth_methods_supported",
                "code_challenge_methods_supported",
                "client_id_metadata_document_supported",
                "authorization_response_iss_parameter_supported",
            ],
        ),
    })
}

/// Parse a token response. `expires_in` accepts a number as sent; `null` means absent, because
/// `Number(null)` is 0 and would mark the token as expired at once.
pub fn parse_oauth_tokens(value: &Value) -> Result<OAuthTokens, OAuthError> {
    let input = object(value, "OAuth token response")?;
    let expires_in = match input.get("expires_in") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => match number.as_f64() {
            Some(expires) if expires.is_finite() => Some(expires),
            _ => return Err(invalid("expires_in")),
        },
        Some(Value::String(text)) if text.is_empty() => None,
        Some(Value::String(text)) => match text.parse::<f64>() {
            Ok(expires) if expires.is_finite() => Some(expires),
            _ => return Err(invalid("expires_in")),
        },
        Some(_) => return Err(invalid("expires_in")),
    };
    Ok(OAuthTokens {
        access_token: required_string(input.get("access_token"), "access_token")?,
        token_type: required_string(input.get("token_type"), "token_type")?,
        expires_in,
        scope: optional_string(input.get("scope"), "scope")?,
        refresh_token: optional_string(input.get("refresh_token"), "refresh_token")?,
        id_token: optional_string(input.get("id_token"), "id_token")?,
        extra: remaining(
            input,
            &[
                "access_token",
                "token_type",
                "expires_in",
                "scope",
                "refresh_token",
                "id_token",
            ],
        ),
    })
}

/// Parse a dynamic client registration response.
pub fn parse_client_information(value: &Value) -> Result<OAuthClientInformationFull, OAuthError> {
    let input = object(value, "OAuth client registration response")?;
    Ok(OAuthClientInformationFull {
        client_id: required_string(input.get("client_id"), "client_id")?,
        client_secret: optional_string(input.get("client_secret"), "client_secret")?,
        client_id_issued_at: input.get("client_id_issued_at").and_then(Value::as_f64),
        client_secret_expires_at: input
            .get("client_secret_expires_at")
            .and_then(Value::as_f64),
        redirect_uris: optional_strings(input.get("redirect_uris"), "redirect_uris")?
            .unwrap_or_default(),
        extra: remaining(
            input,
            &[
                "client_id",
                "client_secret",
                "client_id_issued_at",
                "client_secret_expires_at",
                "redirect_uris",
            ],
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_http_urls_are_never_accepted() {
        let error = parse_protected_resource_metadata(
            &serde_json::json!({"resource": "file:///etc/passwd"}),
        )
        .expect_err("file URL");
        assert!(error.to_string().contains("Invalid"));
        assert!(
            parse_protected_resource_metadata(
                &serde_json::json!({"resource": "https://a.example"})
            )
            .is_ok()
        );
    }

    #[test]
    fn an_absent_or_null_scope_is_not_an_empty_string() {
        let tokens = parse_oauth_tokens(&serde_json::json!({
            "access_token": "a", "token_type": "bearer", "scope": "",
        }))
        .expect("valid");
        assert_eq!(tokens.scope, None);
        // `Number(null)` is 0, which would mark the token expired at once.
        let tokens = parse_oauth_tokens(&serde_json::json!({
            "access_token": "a", "token_type": "bearer", "expires_in": null,
        }))
        .expect("valid");
        assert_eq!(tokens.expires_in, None);
    }

    #[test]
    fn unknown_fields_survive_parsing() {
        let tokens = parse_oauth_tokens(&serde_json::json!({
            "access_token": "a", "token_type": "bearer", "custom": 1,
        }))
        .expect("valid");
        assert_eq!(tokens.extra.get("custom"), Some(&Value::from(1)));
    }

    #[test]
    fn application_type_is_native_for_loopback_and_custom_schemes() {
        assert_eq!(
            application_type(&["http://127.0.0.1:1234/callback".to_string()]),
            "native"
        );
        assert_eq!(
            application_type(&["https://app.example/callback".to_string()]),
            "web"
        );
        assert_eq!(application_type(&["myapp://cb".to_string()]), "native");
    }
}
