// `utils/web-url.ts`: the `http:`/`https:` URL a value names, and how to display one.
//
// Two functions, and each exists because the same launcher also opens files and custom protocols:
//
//   * [`web_url`] answers only for a web URL, because a login flow that followed a `file:` URL would
//     open the wrong thing. The normalization is WHATWG URL parsing, so a control character in the
//     path is percent-encoded rather than left to end a terminal hyperlink early.
//   * [`display_url`] falls back to [`dpi_tui::transform::replace_control_characters`] for anything
//     that is not a web URL: an untrusted string printed as-is could close a hyperlink or send its own
//     escape sequences to the terminal.
//
// ## Why the `url` crate rather than a hand-written parse
//
// `URL.canParse` and `new URL(...).href` are WHATWG URL: scheme default ports are dropped, the host is
// lowercased and punycoded, a backslash in an `http` URL becomes a slash, and a tab or newline inside
// the URL is removed. That is a specification, not a helper, so the port uses the workspace's `url`
// crate (the same one `dpi-mcp` uses for redirect URIs) and answers what the standard says. The oracle
// records the original's verdict on a corpus that reaches every one of those rules.

use dpi_tui::transform::replace_control_characters;

/// `webUrl`: the normalized `http:` or `https:` URL `value` names, or `None`.
///
/// The scheme test is on the parsed URL's protocol, not on the text: `HTTP://example.com` is a web URL
/// and `JAVASCRIPT:alert(1)` is not, and only the parser decides which spelling each is.
#[must_use]
pub fn web_url(value: &str) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    match url.scheme() {
        "https" | "http" => Some(url.as_str().to_owned()),
        _ => None,
    }
}

/// `displayUrl`: the display form of a URL-shaped value, or `value` with control characters replaced.
///
/// The fallback is the whole point: a value that is not a web URL is still printed, so it has to be
/// safe in a terminal, and `replace_control_characters` collapses each run of control characters to one
/// space rather than dropping it.
#[must_use]
pub fn display_url(value: &str) -> String {
    web_url(value).unwrap_or_else(|| replace_control_characters(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_web_url_is_normalized() {
        assert_eq!(
            web_url("HTTP://Example.COM/Path"),
            Some("http://example.com/Path".to_owned())
        );
        assert_eq!(
            web_url("https://example.com"),
            Some("https://example.com/".to_owned())
        );
    }

    #[test]
    fn another_scheme_is_not_a_web_url() {
        assert_eq!(web_url("file:///tmp/x"), None);
        assert_eq!(web_url("javascript:alert(1)"), None);
        assert_eq!(web_url("not a url"), None);
    }

    #[test]
    fn the_display_fallback_replaces_control_characters() {
        assert_eq!(display_url("a\u{7}b\u{1b}[31m"), "a b [31m");
        assert_eq!(
            display_url("https://example.com/a\u{7}b"),
            "https://example.com/a%07b"
        );
    }
}
