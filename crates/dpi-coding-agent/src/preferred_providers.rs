// The preferred partner providers, and the order provider lists are shown in.
//
// `core/preferred-providers.ts` keeps the list free of UI code so it can move into `dpi-ai` once
// provider lists are offered there. Two providers are preferred, in order: Radius and OpenRouter.
// Everything else follows, sorted by display name.
//
// ## Collation
//
// The original sorts with `a.name.localeCompare(b.name)`. Rust has no collation, and pulling in ICU
// for two provider names would be the wrong trade, so [`compare_providers`] reproduces ICU root order
// for printable ASCII - the characters provider names are made of - and falls back to code point for
// anything else. That means `Anthropic` sorts before `OpenAI` (case folds into the primary weight),
// `a` sorts before `A` (lowercase first on the case level), and `Z.AI` sorts after `xAI`.
//
// The table is the runtime's rather than an approximation of it: it was read back by sorting every
// printable ASCII character with Node's `localeCompare`, and the fixture `coding_agent_config`
// records the same comparison for names that differ only in case, punctuation and spacing.

use std::cmp::Ordering;

use crate::provider_matching::ProviderIdentity;
use crate::radius::RADIUS_PROVIDER_ID;

/// Printable ASCII in ICU root collation order with case folded: the primary weight of each
/// character. Derived from `localeCompare` on the runtime (see the module docs).
const ASCII_PRIMARY_ORDER: &str =
    " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789abcdefghijklmnopqrstuvwxyz";

/// Ids of the preferred partner providers, most preferred first.
pub const PREFERRED_PROVIDER_IDS: [&str; 2] = [RADIUS_PROVIDER_ID, "openrouter"];

/// Whether the provider is a preferred partner.
#[must_use]
pub fn is_preferred_provider(provider_id: &str) -> bool {
    PREFERRED_PROVIDER_IDS.contains(&provider_id)
}

/// Orders providers: preferred partners first, in their declared order, then the rest by display
/// name in ICU root order.
#[must_use]
pub fn compare_providers<T: ProviderIdentity>(left: &T, right: &T) -> Ordering {
    let rank = |provider: &T| {
        PREFERRED_PROVIDER_IDS
            .iter()
            .position(|id| *id == provider.provider_id())
            .unwrap_or(PREFERRED_PROVIDER_IDS.len())
    };
    match rank(left).cmp(&rank(right)) {
        Ordering::Equal => compare_display_names(left.provider_name(), right.provider_name()),
        other => other,
    }
}

/// The primary weight of a character: its position in [`ASCII_PRIMARY_ORDER`] after case folding.
/// Characters outside printable ASCII sort after all of it, by code point.
fn primary_weight(character: char) -> u32 {
    if character.is_ascii_graphic() || character == ' ' {
        if let Some(position) = ASCII_PRIMARY_ORDER.find(character.to_ascii_lowercase()) {
            return position as u32;
        }
    }
    1000 + u32::from(character)
}

/// Compares two display names the way `localeCompare` does.
///
/// `extensions/llama/huggingface.ts` sorts quantization names with the same call, so this is shared
/// rather than copied: a second copy of the collation table would be a second thing to keep in step.
pub(crate) fn compare_display_names(left: &str, right: &str) -> Ordering {
    let mut left_chars = left.chars();
    let mut right_chars = right.chars();
    loop {
        match (left_chars.next(), right_chars.next()) {
            (None, None) => break,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(left_char), Some(right_char)) => {
                match primary_weight(left_char).cmp(&primary_weight(right_char)) {
                    Ordering::Equal => {}
                    other => return other,
                }
            }
        }
    }

    // Primary weights are equal, so the names differ only in case: lowercase sorts first.
    for (left_char, right_char) in left.chars().zip(right.chars()) {
        if left_char.is_uppercase() != right_char.is_uppercase() {
            return if left_char.is_uppercase() {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
    }
    Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Provider<'a> {
        id: &'a str,
        name: &'a str,
    }

    impl ProviderIdentity for Provider<'_> {
        fn provider_id(&self) -> &str {
            self.id
        }

        fn provider_name(&self) -> &str {
            self.name
        }
    }

    /// Sorts a list where each display name doubles as the id, lowercased, so the preferred partners
    /// are matched by id as they are in the real list.
    fn sorted(names: &[&'static str]) -> Vec<&'static str> {
        let ids: Vec<String> = names.iter().map(|name| name.to_lowercase()).collect();
        let mut providers: Vec<(&str, &'static str)> = ids
            .iter()
            .map(String::as_str)
            .zip(names.iter().copied())
            .collect();
        providers.sort_by(|left, right| {
            compare_providers(
                &Provider {
                    id: left.0,
                    name: left.1,
                },
                &Provider {
                    id: right.0,
                    name: right.1,
                },
            )
        });
        providers.into_iter().map(|(_, name)| name).collect()
    }

    #[test]
    fn preferred_providers_come_first_in_their_own_order() {
        assert!(is_preferred_provider("radius"));
        assert!(is_preferred_provider("openrouter"));
        assert!(!is_preferred_provider("anthropic"));
        assert_eq!(PREFERRED_PROVIDER_IDS, ["radius", "openrouter"]);
    }

    #[test]
    fn names_sort_in_collation_order() {
        assert_eq!(
            sorted(&[
                "Radius",
                "OpenRouter",
                "Anthropic",
                "OpenAI",
                "Google",
                "xAI",
                "Z.AI"
            ]),
            vec![
                "Radius",
                "OpenRouter",
                "Anthropic",
                "Google",
                "OpenAI",
                "xAI",
                "Z.AI"
            ]
        );
    }

    #[test]
    fn case_and_punctuation_follow_the_runtime() {
        assert_eq!(sorted(&["AI21", "AI 21"]), vec!["AI 21", "AI21"]);
        assert_eq!(sorted(&["A", "a"]), vec!["a", "A"]);
        assert_eq!(sorted(&["_x", "9x"]), vec!["_x", "9x"]);
    }
}
