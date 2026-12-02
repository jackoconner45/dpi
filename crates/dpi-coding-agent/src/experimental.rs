// The experimental-feature switch.
//
// `core/experimental.ts` is one predicate over one environment variable: features that are not ready
// to be on by default are gated behind `DPI_EXPERIMENTAL=1`, so an operator opts a run in explicitly
// and nothing else - not `true`, not `yes`, not a path - enables them.

pub mod source_resolver;

/// `DPI_EXPERIMENTAL`: the variable that opts a run into experimental features.
pub const ENV_EXPERIMENTAL: &str = "DPI_EXPERIMENTAL";

/// Whether experimental features are enabled for this process.
#[must_use]
pub fn are_experimental_features_enabled() -> bool {
    // A non-UTF-8 value cannot be `"1"`, so it is treated as absent.
    experimental_enabled(std::env::var(ENV_EXPERIMENTAL).ok().as_deref())
}

/// The rule [`are_experimental_features_enabled`] applies, given the variable's value.
///
/// Separated from the environment read so a test can state each branch without mutating the process
/// environment, which `std::env::set_var` cannot do safely.
#[must_use]
pub fn experimental_enabled(value: Option<&str>) -> bool {
    matches!(value, Some("1"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exactly_one_enables_experimental_features() {
        assert!(experimental_enabled(Some("1")));
        assert!(!experimental_enabled(Some("true")));
        assert!(!experimental_enabled(Some("yes")));
        assert!(!experimental_enabled(Some("01")));
        assert!(!experimental_enabled(Some("")));
        assert!(!experimental_enabled(None));
    }
}
