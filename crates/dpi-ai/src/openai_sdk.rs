// The `openai` SDK's request construction, shared by the adapters that talk through it.
//
// Both OpenAI adapters (`openai-completions` and `openai-responses`) create the same client class
// and therefore produce the same request envelope: the URL join, the SDK's own default headers, the
// `x-stainless-*` telemetry, the bearer credential, the JSON body headers, and the "a `null` header
// value deletes the name" rule. Only the adapter's own header record and the path differ, so they
// are the parameters here and the merge is written once.
//
// Four details are easy to lose:
//
//   * **The URL is a plain concatenation, not a resolution.** The SDK does
//     `new URL(baseURL + (baseURL.endsWith("/") && path.startsWith("/") ? path.slice(1) : path))`, so
//     `https://x/v1` and `https://x/v1/` both yield `https://x/v1/chat/completions` while
//     `https://x/v1//` yields `https://x/v1//chat/completions`.
//   * **The header set is a `Headers`, so it is sorted by lowercased name.** The SDK builds its own
//     defaults first, then the credential, then the adapter's `defaultHeaders`, then its body
//     headers, so an adapter header never loses to `accept` and always loses to `content-type`.
//   * **`x-stainless-*` describes the SDK, not the request.** `docs/PLAN.md` forbids a library from
//     reading `process.platform`/`arch`/`version`, so those values come from the caller's
//     [`Runtime`]. The SDK's package version is a constant because the dependency is pinned.
//   * **A `null` header override deletes the name after defaults merge.** The SDK's `buildHeaders`
//     deletes as it iterates the override map, so `accept: null` removes its own default. The
//     content-type step runs after that in the SDK's order, which is why a nulled `content-type` is
//     restored rather than removed.

use dpi_ai_core::json::OrderedMap;
use dpi_ai_core::{JsNumber, Runtime};

use crate::headers::Headers;

/// The pinned `openai` SDK version, which its `x-stainless-package-version` header reports.
pub const OPENAI_SDK_VERSION: &str = "7.59.0";

/// The `User-Agent` the SDK sends when the adapter sets none.
pub const SDK_USER_AGENT: &str = "OpenAI/JS 7.59.0";

/// `<baseUrl><path>`, joined the way the SDK's `buildURL` joins it.
///
/// One trailing slash is dropped and the path supplies its own slash, so `https://x/v1` and
/// `https://x/v1/` agree while `https://x/v1//` keeps both.
#[must_use]
pub fn sdk_url(base_url: &str, path: &str) -> String {
    if base_url.ends_with('/') && path.starts_with('/') {
        format!("{base_url}{}", &path[1..])
    } else {
        format!("{base_url}{path}")
    }
}

/// The final request headers: the adapter's record, then the SDK's defaults, credential and body
/// headers.
///
/// `adapter` is what the adapter's `createClient` produced (identity, model headers, dynamic
/// headers, session affinity, then the caller's overrides). `overrides` is the caller's map, needed
/// again after the merge because a `null` there deletes a name the SDK set.
#[must_use]
pub fn sdk_request_headers(
    adapter: &Headers,
    api_key: &str,
    overrides: Option<&OrderedMap<Option<String>>>,
    timeout_ms: Option<JsNumber>,
    runtime: Option<&Runtime>,
) -> Headers {
    // The SDK's own defaults come *before* the adapter's record in its merge order, so a name the
    // adapter set wins; the body headers come after and win over both.
    let mut sdk = Headers::new();
    sdk.set("Accept", "application/json");
    // The SDK's `User-Agent` is its own product string; an adapter identity one overrides it.
    if !adapter.contains("user-agent") {
        sdk.set("User-Agent", SDK_USER_AGENT);
    }
    sdk.set("X-Stainless-Retry-Count", "0");
    if let Some(timeout) = timeout_ms
        .map(JsNumber::get)
        .filter(|timeout| *timeout > 0.0)
    {
        #[allow(clippy::cast_possible_truncation)]
        let seconds = (timeout / 1000.0).trunc() as i64;
        sdk.set("X-Stainless-Timeout", &seconds.to_string());
    }
    for (name, value) in stainless_headers(runtime) {
        sdk.set(name, &value);
    }
    let mut merged = sdk.clone();
    for (name, value) in adapter.iter_insertion() {
        merged.set(name, value);
    }
    if !merged.contains("authorization") && !api_key.is_empty() {
        // `bearerAuth` is part of the SDK's merge, after its defaults and before the adapter's own
        // record, so an explicit `authorization` header still wins.
        merged.set("Authorization", &format!("Bearer {api_key}"));
    }
    // The body headers: `content-type` for a JSON body, which the SDK sets last.
    merged.set("Content-Type", "application/json");
    // A `null` override is applied to the *merged* set, not only to the adapter's record: the SDK's
    // `buildHeaders` deletes the name from the target as it iterates the override map, so
    // `accept: null` removes its own default. The content-type step is after that in the SDK's
    // order, which is why a nulled `content-type` is restored above rather than here.
    if let Some(overrides) = overrides {
        for (name, value) in overrides.iter_in_property_order() {
            if value.is_none() && !name.eq_ignore_ascii_case("content-type") {
                merged.delete(name);
            }
        }
    }
    merged
}

/// The `x-stainless-*` headers the SDK adds, from the caller's [`Runtime`].
///
/// A runtime that names none gets the SDK's `unknown` branch for each.
#[must_use]
pub fn stainless_headers(runtime: Option<&Runtime>) -> Vec<(&'static str, String)> {
    let platform = runtime.map(|runtime| normalize_platform(&runtime.platform));
    let arch = runtime.map(|runtime| normalize_arch(&runtime.arch));
    let runtime_name = runtime
        .and_then(|runtime| runtime.runtime.as_ref())
        .map(|(name, _)| name.clone());
    let runtime_version = runtime
        .and_then(|runtime| runtime.runtime.as_ref())
        .map(|(_, version)| version.clone());
    vec![
        ("X-Stainless-Lang", "js".to_string()),
        (
            "X-Stainless-Package-Version",
            OPENAI_SDK_VERSION.to_string(),
        ),
        (
            "X-Stainless-OS",
            platform.unwrap_or_else(|| "Unknown".to_string()),
        ),
        (
            "X-Stainless-Arch",
            arch.unwrap_or_else(|| "unknown".to_string()),
        ),
        (
            "X-Stainless-Runtime",
            runtime_name.unwrap_or_else(|| "unknown".to_string()),
        ),
        (
            "X-Stainless-Runtime-Version",
            runtime_version.unwrap_or_else(|| "unknown".to_string()),
        ),
    ]
}

/// `normalizePlatform`: `process.platform` as the SDK's header carries it.
fn normalize_platform(platform: &str) -> String {
    let lowered = platform.to_lowercase();
    if lowered.contains("ios") {
        return "iOS".to_string();
    }
    match lowered.as_str() {
        "android" => "Android".to_string(),
        "darwin" => "MacOS".to_string(),
        "win32" => "Windows".to_string(),
        "freebsd" => "FreeBSD".to_string(),
        "openbsd" => "OpenBSD".to_string(),
        "linux" => "Linux".to_string(),
        "" => "Unknown".to_string(),
        other => format!("Other:{other}"),
    }
}

/// `normalizeArch`: `process.arch` as the SDK's header carries it.
fn normalize_arch(arch: &str) -> String {
    match arch {
        "x32" => "x32".to_string(),
        "x86_64" | "x64" => "x64".to_string(),
        "arm" => "arm".to_string(),
        "aarch64" | "arm64" => "arm64".to_string(),
        "" => "unknown".to_string(),
        other => format!("other:{other}"),
    }
}

/// `getClientApiKey`: the caller's key, `"unused"` when a header carries auth, else the failure.
///
/// `hasHeader` ignores an empty value, so a blank `authorization` does not count as auth.
pub fn client_api_key(
    provider: &str,
    api_key: Option<&str>,
    headers: Option<&OrderedMap<Option<String>>>,
) -> Result<String, String> {
    // `if (apiKey)`: an empty string is falsy, so it falls through to the header check.
    if let Some(api_key) = api_key.filter(|api_key| !api_key.is_empty()) {
        return Ok(api_key.to_string());
    }
    let has = |target: &str| {
        headers.is_some_and(|headers| {
            headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case(target)
                    && value
                        .as_ref()
                        .is_some_and(|value| !crate::js::trim(value).is_empty())
            })
        })
    };
    if has("authorization") || has("cf-aig-authorization") {
        return Ok("unused".to_string());
    }
    Err(format!("No API key for provider: {provider}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_url_join_drops_one_trailing_slash() {
        assert_eq!(
            sdk_url("https://api.openai.com/v1", "/responses"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            sdk_url("https://api.openai.com/v1/", "/responses"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            sdk_url("https://api.openai.com/v1//", "/responses"),
            "https://api.openai.com/v1//responses"
        );
    }

    #[test]
    fn the_stainless_set_is_the_sdks_own() {
        let runtime = Runtime::new("linux", "x64", Some(("node", "v26.7.0")));
        let headers: Vec<(&str, String)> = stainless_headers(Some(&runtime));
        assert_eq!(headers[0], ("X-Stainless-Lang", "js".to_string()));
        assert_eq!(headers[2], ("X-Stainless-OS", "Linux".to_string()));
        assert_eq!(headers[3], ("X-Stainless-Arch", "x64".to_string()));
        assert_eq!(headers[4], ("X-Stainless-Runtime", "node".to_string()));
        // A runtime that names nothing gets the SDK's unknown branches.
        let bare = stainless_headers(None);
        assert_eq!(bare[2], ("X-Stainless-OS", "Unknown".to_string()));
        assert_eq!(bare[3], ("X-Stainless-Arch", "unknown".to_string()));
    }

    #[test]
    fn a_header_is_enough_and_a_blank_one_is_not() {
        let mut blank = OrderedMap::new();
        blank.insert("authorization", Some("  ".to_string()));
        assert_eq!(
            client_api_key("openai", None, Some(&blank)),
            Err("No API key for provider: openai".to_string())
        );
        let mut present = OrderedMap::new();
        present.insert("Authorization", Some("Bearer x".to_string()));
        assert_eq!(
            client_api_key("openai", None, Some(&present)),
            Ok("unused".to_string())
        );
    }
}
