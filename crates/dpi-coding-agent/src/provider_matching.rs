// Matching a provider reference the way the CLI and the model selector do.
//
// `core/provider-matching.ts` matches a `--provider` argument against provider ids and display names:
// exactly, after trimming the reference and folding case. There is no prefix or fuzzy matching, so a
// reference that only nearly names a provider names none, and a blank reference names nothing rather
// than everything - which is what makes an empty `--provider=` a usage error instead of a wildcard.
//
// The original takes a structural `{ id, name }`; Rust needs it named, so [`ProviderIdentity`] is that
// bound. Both this module and `preferred-providers.rs` sort and filter the same lists, so the trait
// lives here and is used there.

/// A provider as the list functions see it: an id and a display name.
pub trait ProviderIdentity {
    /// The provider's id, which is what a request names.
    fn provider_id(&self) -> &str;
    /// The provider's display name.
    fn provider_name(&self) -> &str;
}

/// Every provider whose id or display name equals `provider_ref`, ignoring case and surrounding
/// whitespace.
#[must_use]
pub fn find_matching_providers<'a, T: ProviderIdentity>(
    providers: &'a [T],
    provider_ref: &str,
) -> Vec<&'a T> {
    let normalized = provider_ref.trim().to_lowercase();
    if normalized.is_empty() {
        return Vec::new();
    }
    providers
        .iter()
        .filter(|provider| {
            provider.provider_id().to_lowercase() == normalized
                || provider.provider_name().to_lowercase() == normalized
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Provider {
        id: &'static str,
        name: &'static str,
    }

    impl ProviderIdentity for Provider {
        fn provider_id(&self) -> &str {
            self.id
        }

        fn provider_name(&self) -> &str {
            self.name
        }
    }

    fn providers() -> Vec<Provider> {
        vec![
            Provider {
                id: "a",
                name: "Alpha",
            },
            Provider {
                id: "B",
                name: "beta",
            },
            Provider {
                id: "c",
                name: " Alpha ",
            },
        ]
    }

    fn matched(reference: &str) -> Vec<&'static str> {
        let providers = providers();
        find_matching_providers(&providers, reference)
            .into_iter()
            .map(|provider| provider.id)
            .collect()
    }

    #[test]
    fn an_id_matches_ignoring_case() {
        assert_eq!(matched("a"), vec!["a"]);
        assert_eq!(matched("A"), vec!["a"]);
        assert_eq!(matched("b"), vec!["B"]);
    }

    #[test]
    fn a_display_name_matches_after_trimming() {
        assert_eq!(matched("alpha"), vec!["a"]);
        assert_eq!(matched("  ALPHA "), vec!["a"]);
    }

    #[test]
    fn a_blank_reference_matches_nothing() {
        assert!(matched("").is_empty());
        assert!(matched("   ").is_empty());
    }

    #[test]
    fn a_near_miss_matches_nothing() {
        assert!(matched("alph").is_empty());
    }
}
