// The built-in Radius provider's identity and gateway URLs.
//
// `core/radius.ts` names the provider, the environment variable that overrides its gateway, and the
// MCP endpoint the gateway signs in to. The gateway URL is normalised on every use so a value a user
// wrote without a scheme, or with a trailing slash, still addresses the same origin.
//
// `normalizeRadiusGatewayUrl` and `DEFAULT_RADIUS_GATEWAY` live in `@earendil-works/pi-ai`'s
// `providers/radius-config.ts`, which this crate does not port (`dpi-ai` is a separate crate and a
// separate slice). The rule is three lines and is reproduced here so `core/radius.ts` can be ported
// whole; when `dpi-ai`'s copy lands, this should re-export it instead.

/// `RADIUS_PROVIDER_ID`: the id Radius models and credentials are keyed by.
pub const RADIUS_PROVIDER_ID: &str = "radius";

/// `ENV_RADIUS_GATEWAY`: the variable that overrides the gateway origin.
pub const ENV_RADIUS_GATEWAY: &str = "DPI_RADIUS_GATEWAY";

/// `DEFAULT_RADIUS_GATEWAY`, from `providers/radius-config.ts`.
pub const DEFAULT_RADIUS_GATEWAY: &str = "https://radius.pi.dev";

/// `RADIUS_MCP_URL`: the MCP endpoint of the gateway the built-in provider signs in to.
///
/// Written out rather than formatted because it is a constant in the original too; the test below
/// recomputes it from [`DEFAULT_RADIUS_GATEWAY`] so the two cannot drift.
pub const RADIUS_MCP_URL: &str = "https://radius.pi.dev/mcp";

/// Radius gateway origin, honouring the `DPI_RADIUS_GATEWAY` override.
///
/// The variable is read here, at the call site, as the original reads it: a test that needs a
/// specific value states it through [`resolve_radius_gateway_url`] instead of the environment.
#[must_use]
pub fn get_radius_gateway_url() -> String {
    // A non-UTF-8 value cannot be a URL, so it is treated as absent rather than lossily converted.
    let value = std::env::var(ENV_RADIUS_GATEWAY).ok();
    resolve_radius_gateway_url(value.as_deref())
}

/// The rule [`get_radius_gateway_url`] applies, given the variable's value.
///
/// `None` means the variable is unset, and falls back to [`DEFAULT_RADIUS_GATEWAY`]; an empty string
/// is used as written, exactly as the original's `??` does.
#[must_use]
pub fn resolve_radius_gateway_url(value: Option<&str>) -> String {
    normalize_radius_gateway_url(value.unwrap_or(DEFAULT_RADIUS_GATEWAY))
}

/// `normalizeRadiusGatewayUrl`: give the value a scheme when it has none, then drop trailing slashes.
#[must_use]
pub fn normalize_radius_gateway_url(value: &str) -> String {
    let with_scheme = if has_http_scheme(value) {
        value.to_owned()
    } else {
        format!("https://{value}")
    };
    with_scheme.trim_end_matches('/').to_owned()
}

/// Whether the value already starts with `http://` or `https://`, compared case-insensitively as the
/// original's `/^https?:\/\//iu` test does.
fn has_http_scheme(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://")
        || bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mcp_url_is_the_normalised_default_gateway() {
        assert_eq!(
            RADIUS_MCP_URL,
            format!(
                "{}/mcp",
                normalize_radius_gateway_url(DEFAULT_RADIUS_GATEWAY)
            )
        );
    }

    #[test]
    fn a_scheme_is_added_once() {
        assert_eq!(
            normalize_radius_gateway_url("radius.pi.dev"),
            "https://radius.pi.dev"
        );
        assert_eq!(
            normalize_radius_gateway_url("https://radius.pi.dev/"),
            "https://radius.pi.dev"
        );
        assert_eq!(normalize_radius_gateway_url("http://x//"), "http://x");
    }

    #[test]
    fn an_upper_case_scheme_is_recognised_and_kept() {
        assert_eq!(normalize_radius_gateway_url("HTTPS://X/"), "HTTPS://X");
    }

    #[test]
    fn a_gateway_without_a_url_scheme_is_prefixed_like_any_other_value() {
        assert_eq!(normalize_radius_gateway_url("ftp://y"), "https://ftp://y");
        assert_eq!(normalize_radius_gateway_url(""), "https:");
    }

    #[test]
    fn the_default_is_used_only_when_the_override_is_absent() {
        assert_eq!(resolve_radius_gateway_url(None), DEFAULT_RADIUS_GATEWAY);
        assert_eq!(resolve_radius_gateway_url(Some("")), "https:");
        assert_eq!(
            resolve_radius_gateway_url(Some("gateway.example/")),
            "https://gateway.example"
        );
    }
}
