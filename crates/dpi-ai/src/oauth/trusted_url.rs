// Trusted URLs: `packages/ai/src/auth/oauth/trusted-url.ts`.
//
// A login flow opens server-supplied URLs with the platform URL handler, which would also launch a
// `file:` URL or a custom protocol handler, so only `http:`/`https:` are accepted. The value is
// returned **normalized** (`new URL(value).href`), because the flow embeds it in a terminal
// hyperlink and normalization percent-encodes the control characters a terminal would otherwise
// interpret.
//
// There is no third outcome: a value that is not a parseable absolute http(s) URL is `None`.

/// `trustedHttpUrl`: the normalized `http:`/`https:` URL `value` names, or `None`.
#[must_use]
pub fn trusted_http_url(value: &str) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.as_str().to_string())
}

/// `new URL(value)`'s query parameters, as `searchParams.get(name)` sees them.
///
/// A login flow reads `code`, `state`, `error`, `error_description`, `client_id`, `redirect_uri` and
/// `callback_url` out of a pasted redirect URL, so the first value of each name is what it needs.
#[must_use]
pub fn query_param(url: &url::Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// `value.trim()` followed by `new URL`, which is how a pasted redirect URL is read.
#[must_use]
pub fn parse_pasted(value: &str) -> Option<url::Url> {
    url::Url::parse(crate::js::trim(value)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_http_and_https_survive_normalization() {
        assert_eq!(
            trusted_http_url("HTTPS://ACCOUNTS.X.AI:443/oauth2/device"),
            Some("https://accounts.x.ai/oauth2/device".to_string())
        );
        assert_eq!(
            trusted_http_url("https://github.com/login/\u{1b}]8;;evil"),
            Some("https://github.com/login/%1B]8;;evil".to_string())
        );
        assert_eq!(trusted_http_url("file:///etc/passwd"), None);
        assert_eq!(trusted_http_url("javascript:alert(1)"), None);
        assert_eq!(trusted_http_url("not a url"), None);
    }

    #[test]
    fn a_query_parameter_decodes_and_the_first_value_wins() {
        let url = parse_pasted("http://localhost:1455/auth/callback?code=a+b&state=s&code=second")
            .expect("a URL");
        assert_eq!(query_param(&url, "code").as_deref(), Some("a b"));
        assert_eq!(query_param(&url, "state").as_deref(), Some("s"));
        assert_eq!(query_param(&url, "missing"), None);
    }
}
