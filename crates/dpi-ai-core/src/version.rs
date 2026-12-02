// The `@earendil-works/pi-ai` package version.
//
// `utils/version.ts` is one constant, and it is not decoration: it is the default version in the
// detailed `User-Agent` (see [`crate::identity::format_user_agent`]), so a renamed constant changes
// what every provider sees. `tools/suites/ai_utils.mjs` records it from the original, so the two
// cannot drift without the oracle failing.

/// `DPI_AI_VERSION`: the package version, `1.6.1`.
pub const DPI_AI_VERSION: &str = "1.6.1";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_is_three_numeric_parts() {
        let parts: Vec<&str> = DPI_AI_VERSION.split('.').collect();
        assert_eq!(parts.len(), 3, "{DPI_AI_VERSION}");
        assert!(parts.iter().all(|part| part.parse::<u32>().is_ok()));
    }
}
