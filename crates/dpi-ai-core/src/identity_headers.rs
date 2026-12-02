// Identifying the calling app to a provider: merging identities, and the headers they become.
//
// `utils/identity.ts`, on top of the data types in [`crate::identity`]. Three things are decided
// here that are easy to get subtly wrong:
//
//   * **Merging is three-state.** A later identity wins field by field, and an *absent* field is
//     skipped while a `null` attribution is a value that turns attribution off. That is why
//     [`ClientIdentity::attribution`] is an `Option<Option<_>>`.
//   * **The `User-Agent` reads the runtime.** `formatUserAgent` uses `process.platform`,
//     `process.arch` and `process.versions`, which `docs/PLAN.md` forbids a library from reading.
//     So the runtime description is an argument ([`Runtime`]) rather than a global read: the same
//     function, with the host's values supplied by the caller that has them. `Runtime::host()`
//     builds one from the running process for a caller that just wants the original's answer.
//   * **Provider detection is by provider id or by base URL host**, and the host test is an exact
//     hostname match (`new URL(baseUrl).hostname`, which lowercases and drops the port), not a
//     substring. OpenRouter is the exception: the original tests `baseUrl.includes("openrouter.ai")`,
//     a substring, so a proxy path containing that text still matches. A URL that does not parse
//     matches no host, which is why [`hostname_of`] reports `None` instead of guessing.

use serde::{Deserialize, Serialize};

use crate::identity::{ClientAttribution, ClientIdentity, UserAgentMode, UserAgentPreset};
use crate::json::OrderedMap;
use crate::version::DPI_AI_VERSION;

/// dpi's own attribution, `DPI_ATTRIBUTION`.
///
/// Used by `dpi-agent-core`, `pi-durable` and the coding agent, so it is a constant rather than a
/// default: a caller merges it in explicitly and can turn it off with `attribution: null`.
#[must_use]
pub fn dpi_attribution() -> ClientAttribution {
    ClientAttribution {
        name: "dpi".to_string(),
        url: "https://github.com/jackoconner45/dpi".to_string(),
        categories: Some(vec!["cli-agent".to_string()]),
        extra: crate::Extra::new(),
    }
}

/// `DPI_ATTRIBUTION`, for a caller that wants it by value without a function call.
impl ClientAttribution {
    /// dpi's attribution: `{ name: "dpi", url: "https://github.com/jackoconner45/dpi", categories: ["cli-agent"] }`.
    #[must_use]
    pub fn dpi() -> Self {
        dpi_attribution()
    }
}

/// Merges identities field by field, `mergeClientIdentity`.
///
/// Later sources win and absent fields are skipped. `None` when no source supplied anything, which
/// is what the original returns for `mergeClientIdentity()` and for `mergeClientIdentity(undefined)`:
/// an identity that says nothing is not the same value as an empty one, because `None` inherits and
/// `{}` explicitly inherits per field.
#[must_use]
pub fn merge_client_identity(sources: &[Option<&ClientIdentity>]) -> Option<ClientIdentity> {
    let mut merged: Option<ClientIdentity> = None;
    for source in sources.iter().flatten() {
        let entry = merged.get_or_insert_with(ClientIdentity::default);
        if source.user_agent.is_some() {
            entry.user_agent = source.user_agent.clone();
        }
        // `!== undefined`, so a present `Some(None)` (an explicit `null`) is copied and turns
        // attribution off, while an absent one inherits.
        if source.attribution.is_some() {
            entry.attribution = source.attribution.clone();
        }
        if source.version.is_some() {
            entry.version = source.version.clone();
        }
        // Unknown members are carried the way the original's `{ ...merged }` spread carries them.
        for (key, value) in source.extra.iter() {
            entry.extra.insert(key, value.clone());
        }
    }
    merged
}

/// The version in the detailed `User-Agent`, `getClientVersion`.
#[must_use]
pub fn get_client_version(identity: Option<&ClientIdentity>) -> String {
    identity
        .and_then(|identity| identity.version.clone())
        .unwrap_or_else(|| DPI_AI_VERSION.to_string())
}

/// What the detailed `User-Agent` says about the runtime: `<runtime>/<version>` and the platform.
///
/// The original reads `process.versions.bun`, `process.version`, `process.platform` and
/// `process.arch`. Those are behaviour of the host, so they are data here and the caller supplies
/// them. `None` (no runtime known) is the original's "outside Node.js and Bun" branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Runtime {
    /// `process.platform`, e.g. `"linux"`.
    pub platform: String,
    /// `process.arch`, e.g. `"x64"`.
    pub arch: String,
    /// The runtime and its version, e.g. `("node", "v26.7.0")` or `("bun", "1.2.3")`.
    pub runtime: Option<(String, String)>,
}

impl Runtime {
    /// A runtime description built from `platform`, `arch`, runtime name and runtime version.
    #[must_use]
    pub fn new(
        platform: impl Into<String>,
        arch: impl Into<String>,
        runtime: Option<(&str, &str)>,
    ) -> Self {
        Self {
            platform: platform.into(),
            arch: arch.into(),
            runtime: runtime.map(|(name, version)| (name.to_string(), version.to_string())),
        }
    }

    /// The host's own values, read once.
    ///
    /// This is the one place the crate looks at the environment, and it is a helper the caller
    /// opts into rather than something [`format_user_agent`] does: a test supplies its own
    /// [`Runtime`] instead.
    #[must_use]
    pub fn host() -> Self {
        Self {
            platform: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            // Rust has no runtime version to report: there is no `node`/`bun` distinction here, so
            // the original's runtime segment is absent. A caller that wants it sets one explicitly.
            runtime: None,
        }
    }
}

/// The `User-Agent` value of an identity, `formatUserAgent`.
///
/// `"short"` is `dpi`; `{ custom }` is the value; `"detailed"` (the default) is
/// `dpi/<version> (<platform>; <runtime>/<version>; <arch>)`, or `dpi/<version> (browser)` when the
/// runtime is unknown.
#[must_use]
pub fn format_user_agent(identity: Option<&ClientIdentity>, runtime: Option<&Runtime>) -> String {
    let mode = identity
        .and_then(|identity| identity.user_agent.clone())
        .unwrap_or_default();
    match mode {
        UserAgentMode::Custom { custom } => custom,
        UserAgentMode::Named(UserAgentPreset::Short) => "dpi".to_string(),
        UserAgentMode::Named(UserAgentPreset::Detailed) => {
            let product = format!("dpi/{}", get_client_version(identity));
            match runtime {
                Some(runtime) => match &runtime.runtime {
                    Some((name, version)) => {
                        format!(
                            "{product} ({}; {name}/{version}; {})",
                            runtime.platform, runtime.arch
                        )
                    }
                    // `browser`: the original's branch when neither `node` nor `bun` is present.
                    None => format!("{product} (browser)"),
                },
                None => format!("{product} (browser)"),
            }
        }
    }
}

/// The provider and endpoint a request goes to, `ClientIdentityTarget`.
///
/// Plain data, like the identity it is answered from, so it serialises: a caller that records which
/// headers were sent can record the target that decided them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientIdentityTarget {
    /// The provider id, e.g. `"openrouter"`.
    pub provider: String,
    /// The endpoint, e.g. `"https://openrouter.ai/api/v1"`.
    pub base_url: String,
}

impl ClientIdentityTarget {
    /// A target for a provider and its base URL.
    #[must_use]
    pub fn new(provider: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            base_url: base_url.into(),
        }
    }

    /// Whether a base URL's hostname is exactly `expected`.
    ///
    /// `new URL(baseUrl).hostname`, so the comparison is case-insensitive, drops the port and drops
    /// any path; a URL that does not parse matches nothing. The parse is the minimum `new URL`
    /// needs for the host: a scheme, `://`, then the authority up to `/`, `?` or `#`, then `@`-split
    /// for userinfo (the host is after the last one) and IPv6 brackets, then the port.
    fn matches_host(&self, expected: &str) -> bool {
        hostname_of(&self.base_url).is_some_and(|host| host.eq_ignore_ascii_case(expected))
    }

    /// Whether the target is OpenRouter: by provider id or by any mention of its host in the URL.
    fn is_open_router(&self) -> bool {
        self.provider == "openrouter" || self.base_url.contains("openrouter.ai")
    }

    /// Whether the target is NVIDIA NIM: by provider id or by an exact host match.
    fn is_nvidia_nim(&self) -> bool {
        self.provider == "nvidia" || self.matches_host("integrate.api.nvidia.com")
    }

    /// Whether the target is OpenCode: by either provider id or by an exact host match.
    fn is_open_code(&self) -> bool {
        self.provider == "opencode"
            || self.provider == "opencode-go"
            || self.matches_host("opencode.ai")
    }
}

/// The hostname of an absolute URL, `new URL(baseUrl).hostname`, or `None` when it does not parse.
///
/// Lowercased, without a port, and without brackets around an IPv6 literal, which is what
/// `URL.hostname` yields.
#[must_use]
pub fn hostname_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    // A scheme is `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`; `new URL` rejects anything else, and
    // a relative or scheme-less string never reaches a host.
    if scheme.is_empty() || !scheme.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    if !scheme
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .filter(|authority| !authority.is_empty())?;
    // Userinfo is before the last `@`; the host is what follows.
    let host_and_port = authority.rsplit('@').next()?;
    let host = if let Some(bracketed) = host_and_port.strip_prefix('[') {
        // `[::1]:8080`: the literal ends at the closing bracket.
        let end = bracketed.find(']')?;
        &bracketed[..end]
    } else {
        host_and_port.split(':').next()?
    };
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// Provider attribution headers of an identity for a request target, `getAttributionHeaders`.
///
/// Empty when attribution is off (absent or `null`). The NVIDIA header capitalises the app name
/// because that provider expects an origin such as `dpi`, and the OpenRouter category header is
/// omitted when there are no categories.
#[must_use]
pub fn get_attribution_headers(
    target: &ClientIdentityTarget,
    identity: Option<&ClientIdentity>,
) -> OrderedMap<String> {
    let mut headers = OrderedMap::new();
    let attribution =
        identity.and_then(|identity| identity.attribution.as_ref().and_then(Option::as_ref));
    let Some(attribution) = attribution else {
        return headers;
    };
    if target.is_open_router() {
        headers.insert("HTTP-Referer", attribution.url.clone());
        headers.insert("X-OpenRouter-Title", attribution.name.clone());
        if let Some(categories) = &attribution.categories {
            if !categories.is_empty() {
                headers.insert("X-OpenRouter-Categories", categories.join(","));
            }
        }
        return headers;
    }
    if target.is_nvidia_nim() {
        headers.insert(
            "X-BILLING-INVOKE-ORIGIN",
            capitalise_first(&attribution.name),
        );
        return headers;
    }
    if target.is_open_code() {
        headers.insert("x-opencode-client", attribution.name.clone());
        return headers;
    }
    headers
}

/// `name.charAt(0).toUpperCase() + name.slice(1)`.
///
/// `charAt` is one UTF-16 unit, so the first character is uppercased alone: a multi-character
/// uppercase mapping (German `ß` to `SS`) is not applied to the rest, matching `toUpperCase` on a
/// single code unit. An empty name stays empty.
fn capitalise_first(name: &str) -> String {
    let mut characters = name.chars();
    match characters.next() {
        None => String::new(),
        Some(first) => {
            let mut out = String::new();
            for upper in first.to_uppercase() {
                out.push(upper);
            }
            out.push_str(characters.as_str());
            out
        }
    }
}

/// OpenCode's per-conversation routing header, `getOpenCodeSessionHeaders`.
///
/// `None` without a session id (including an empty one, which is falsy) or for other targets.
#[must_use]
pub fn get_open_code_session_headers(
    target: &ClientIdentityTarget,
    session_id: Option<&str>,
) -> Option<OrderedMap<String>> {
    let session_id = session_id.filter(|id| !id.is_empty())?;
    if !target.is_open_code() {
        return None;
    }
    let mut headers = OrderedMap::new();
    headers.insert("x-opencode-session", session_id.to_string());
    Some(headers)
}

/// The default headers an identity adds to a request, `getIdentityHeaders`.
///
/// `User-Agent` first, then the attribution headers. APIs apply these below model, provider and
/// request headers, so a configured header overrides them.
#[must_use]
pub fn get_identity_headers(
    target: &ClientIdentityTarget,
    identity: Option<&ClientIdentity>,
    runtime: Option<&Runtime>,
) -> OrderedMap<String> {
    let mut headers = OrderedMap::new();
    headers.insert("User-Agent", format_user_agent(identity, runtime));
    for (name, value) in get_attribution_headers(target, identity).iter() {
        headers.insert(name, value.clone());
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(json: &str) -> ClientIdentity {
        serde_json::from_str(json).expect("identity")
    }

    #[test]
    fn merging_skips_absent_fields_and_keeps_the_latest() {
        let first = identity(r#"{"userAgent":"short","version":"1.0.0"}"#);
        let second = identity(r#"{"version":"2.0.0"}"#);
        let merged = merge_client_identity(&[Some(&first), Some(&second)]).expect("merged");
        assert_eq!(merged.version.as_deref(), Some("2.0.0"));
        assert_eq!(
            merged.user_agent,
            Some(UserAgentMode::Named(UserAgentPreset::Short))
        );
    }

    #[test]
    fn a_null_attribution_turns_attribution_off() {
        let first = identity(r#"{"attribution":{"name":"dpi","url":"https://pi.dev"}}"#);
        let second = identity(r#"{"attribution":null}"#);
        let merged = merge_client_identity(&[Some(&first), Some(&second)]).expect("merged");
        assert_eq!(merged.attribution, Some(None));
    }

    #[test]
    fn nothing_to_merge_is_none() {
        assert!(merge_client_identity(&[None, None]).is_none());
        assert!(merge_client_identity(&[]).is_none());
    }

    #[test]
    fn the_user_agent_follows_the_mode() {
        let runtime = Runtime::new("linux", "x64", Some(("node", "v26.7.0")));
        assert_eq!(
            format_user_agent(None, Some(&runtime)),
            "dpi/1.6.1 (linux; node/v26.7.0; x64)"
        );
        assert_eq!(format_user_agent(None, None), "dpi/1.6.1 (browser)");
        let short = identity(r#"{"userAgent":"short"}"#);
        assert_eq!(format_user_agent(Some(&short), Some(&runtime)), "dpi");
        let custom = identity(r#"{"userAgent":{"custom":"my-app/1"}}"#);
        assert_eq!(format_user_agent(Some(&custom), None), "my-app/1");
    }

    #[test]
    fn attribution_headers_depend_on_the_target() {
        let dpi = identity(
            r#"{"attribution":{"name":"dpi","url":"https://pi.dev","categories":["cli-agent"]}}"#,
        );
        let open_router = get_attribution_headers(
            &ClientIdentityTarget::new("openrouter", "https://openrouter.ai/api/v1"),
            Some(&dpi),
        );
        assert_eq!(
            open_router.get("HTTP-Referer"),
            Some(&"https://pi.dev".to_string())
        );
        assert_eq!(
            open_router.get("X-OpenRouter-Categories"),
            Some(&"cli-agent".to_string())
        );

        let nvidia = get_attribution_headers(
            &ClientIdentityTarget::new("custom", "https://integrate.api.nvidia.com/v1"),
            Some(&dpi),
        );
        assert_eq!(
            nvidia.get("X-BILLING-INVOKE-ORIGIN"),
            Some(&"Dpi".to_string())
        );

        let other = get_attribution_headers(
            &ClientIdentityTarget::new("anthropic", "https://api.anthropic.com"),
            Some(&dpi),
        );
        assert!(other.is_empty());
    }

    #[test]
    fn a_hostname_is_lowercased_and_loses_its_port() {
        assert_eq!(
            hostname_of("https://OPENROUTER.AI:443/api").as_deref(),
            Some("openrouter.ai")
        );
        assert_eq!(hostname_of("https://[::1]:8080/x").as_deref(), Some("::1"));
        assert_eq!(
            hostname_of("https://user:pw@a.dev/x").as_deref(),
            Some("a.dev")
        );
        assert_eq!(hostname_of("not a url"), None);
        assert_eq!(hostname_of("mailto:a@b.dev"), None);
    }
}
