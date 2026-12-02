// The identity headers a request carries.
//
// `utils/identity.ts`'s `getIdentityHeaders` is one line: the `User-Agent` plus the provider's
// attribution headers. The identity data and both header builders live in
// [`dpi_ai_core::identity_headers`], because `packages/agent` and the coding agent read them too; this
// module is the request-time wrapper that turns them into a record.
//
// It is a `Record<string, string>`, not a `Headers`: `getIdentityHeaders` returns a plain object that
// the caller merges with `providerHeadersToRecord`, which keeps each name's case. `User-Agent` reaches
// the wire capitalised for that reason, and a recorded request shows it that way.

use dpi_ai_core::ClientIdentityTarget;
use dpi_ai_core::identity_headers::{format_user_agent, get_attribution_headers};
use dpi_ai_core::json::OrderedMap;
use dpi_ai_core::{ClientIdentity, Runtime};

/// `getIdentityHeaders`: `User-Agent` and attribution, in that order.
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

/// The target a model's requests go to, which is what decides the attribution headers.
#[must_use]
pub fn target_of(provider: &str, base_url: &str) -> ClientIdentityTarget {
    ClientIdentityTarget::new(provider, base_url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::identity_headers::dpi_attribution;

    fn identity(json: &str) -> ClientIdentity {
        serde_json::from_str(json).expect("identity")
    }

    #[test]
    fn the_user_agent_comes_first_and_keeps_its_case() {
        let headers = get_identity_headers(
            &target_of("anthropic", "https://api.anthropic.com"),
            None,
            None,
        );
        let names: Vec<&str> = headers.keys().collect();
        assert_eq!(names, vec!["User-Agent"]);
    }

    #[test]
    fn attribution_is_added_for_openrouter() {
        let mut identity = identity(r#"{"version":"9.9.9"}"#);
        identity.attribution = Some(Some(dpi_attribution()));
        let headers = get_identity_headers(
            &target_of("openrouter", "https://openrouter.ai/api/v1"),
            Some(&identity),
            None,
        );
        assert_eq!(
            headers.get("HTTP-Referer"),
            Some(&"https://github.com/jackoconner45/dpi".to_string())
        );
        assert_eq!(headers.get("X-OpenRouter-Title"), Some(&"dpi".to_string()));
        assert_eq!(
            headers.get("X-OpenRouter-Categories"),
            Some(&"cli-agent".to_string())
        );
    }
}
