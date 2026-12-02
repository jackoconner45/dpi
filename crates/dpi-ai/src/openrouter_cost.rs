// OpenRouter's reported cost: `utils/openrouter-cost.ts`.
//
// An OpenRouter response can carry the amount it actually billed, which beats the catalog estimate
// because the catalog cannot know about routing, discounts or BYOK. Applying it is a small rule with
// a lot of leave-alone paths, and every one of them matters: a cost that is silently replaced with
// `null`, or a total summed from a `null` upstream cost, corrupts a number a caller may show or bill
// against.
//
// Measured, with a catalog total of `0.003`:
//
//     cost 0.25, is_byok false                  -> total 0.25,  fromProvider true
//     cost 0,    is_byok false                  -> total 0,     fromProvider true
//     cost 0.25, is_byok true, upstream 0.5     -> total 0.75,  fromProvider true
//     cost 0.25, is_byok true, upstream null,
//                prompt 0.2 + completion 0.3    -> total 0.75,  fromProvider true
//     cost 0.25, is_byok undefined              -> total 0.003 unchanged
//     cost 0.25, is_byok true, no details       -> total 0.003 unchanged
//     cost null / negative / NaN                -> total 0.003 unchanged
//     BYOK, upstream null, a part invalid       -> total 0.003 unchanged
//
// Two rows are the traps:
//
//   * `is_byok: undefined` is **neither** branch. The original tests `=== false` then `=== true`, so
//     an absent flag leaves the catalog total alone even though `cost` is valid. A port that treated
//     a missing flag as "not BYOK" would replace the total on a response that did not say.
//   * A BYOK row with `upstream_inference_cost: null` sums the prompt and completion parts, and if
//     **either** is not a valid cost the whole application is abandoned rather than summed partially.
//
// `isOpenRouterModel` matches by provider id or by a host substring. The substring is a plain
// `includes`, so `https://openrouter.ai.evil/v1` matches too - recorded as-is rather than tightened,
// because tightening it would change which models get the rule.

use dpi_ai_core::{JsNumber, Usage};

/// `isOpenRouterModel`: by provider id, which survives a base URL override, or by host.
#[must_use]
pub fn is_openrouter_model(provider: &str, base_url: &str) -> bool {
    provider == "openrouter" || base_url.contains("openrouter.ai")
}

/// `isValidCost`: a finite, non-negative number.
fn is_valid_cost(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite() && *value >= 0.0)
}

/// OpenRouter's usage accounting, as reported.
///
/// `cost` and each upstream figure are `Option` because the wire may send `null`; `is_byok` is
/// `Option` because the wire may omit it, and an omitted flag is deliberately not the same as
/// `false`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReportedCost {
    /// The amount charged to the account.
    pub cost: Option<f64>,
    /// Whether the caller's own upstream key was used.
    pub is_byok: Option<bool>,
    /// The upstream breakdown, when OpenRouter reports one.
    pub details: Option<UpstreamDetails>,
}

/// `cost_details`: what the upstream provider charged.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UpstreamDetails {
    /// The upstream total, which may be `null` in favour of the two parts.
    pub upstream_inference_cost: Option<f64>,
    /// Upstream prompt cost.
    pub upstream_inference_prompt_cost: Option<f64>,
    /// Upstream completion cost.
    pub upstream_inference_completions_cost: Option<f64>,
}

/// `applyOpenRouterReportedCost`: replace the catalog total with the billed amount.
///
/// Returns `true` when the total was replaced, which the tests assert instead of inferring it from
/// the unchanged-from-catalog value.
pub fn apply_reported_cost(usage: &mut Usage, reported: &ReportedCost) -> bool {
    let Some(cost) = is_valid_cost(reported.cost) else {
        return false;
    };

    // `=== false`, not "not true": an absent flag is neither branch and leaves the total alone.
    if reported.is_byok == Some(false) {
        usage.cost.total = JsNumber::new(cost);
        usage.cost.total_from_provider = Some(true);
        return true;
    }

    if reported.is_byok == Some(true) {
        let Some(details) = reported.details.as_ref() else {
            return false;
        };
        let upstream = match details.upstream_inference_cost {
            Some(value) => value,
            None => {
                // A `null` upstream total means it is to be derived from the two parts, and both
                // must be valid: a partial sum would under-report.
                let (Some(prompt), Some(completion)) = (
                    is_valid_cost(details.upstream_inference_prompt_cost),
                    is_valid_cost(details.upstream_inference_completions_cost),
                ) else {
                    return false;
                };
                prompt + completion
            }
        };
        let Some(upstream) = is_valid_cost(Some(upstream)) else {
            return false;
        };
        usage.cost.total = JsNumber::new(cost + upstream);
        usage.cost.total_from_provider = Some(true);
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The catalog total every case starts from, so a replaced total is visible.
    fn catalog() -> Usage {
        let mut usage = Usage::zero();
        usage.cost.total = JsNumber::new(0.003);
        usage
    }

    fn details() -> UpstreamDetails {
        UpstreamDetails {
            upstream_inference_cost: Some(0.5),
            upstream_inference_prompt_cost: Some(0.2),
            upstream_inference_completions_cost: Some(0.3),
        }
    }

    fn reported(
        cost: Option<f64>,
        is_byok: Option<bool>,
        details: Option<UpstreamDetails>,
    ) -> ReportedCost {
        ReportedCost {
            cost,
            is_byok,
            details,
        }
    }

    /// Applies and returns the total and the provider flag, so each row reads as measured.
    fn applied(
        cost: Option<f64>,
        is_byok: Option<bool>,
        details: Option<UpstreamDetails>,
    ) -> (f64, Option<bool>) {
        let mut usage = catalog();
        apply_reported_cost(&mut usage, &reported(cost, is_byok, details));
        (usage.cost.total.get(), usage.cost.total_from_provider)
    }

    #[test]
    fn a_non_byok_charge_replaces_the_catalog_total() {
        assert_eq!(applied(Some(0.25), Some(false), None), (0.25, Some(true)));
        // Zero is a valid cost, and must be applied rather than treated as absent.
        assert_eq!(applied(Some(0.0), Some(false), None), (0.0, Some(true)));
    }

    #[test]
    fn a_byok_charge_adds_the_upstream_total() {
        assert_eq!(
            applied(Some(0.25), Some(true), Some(details())),
            (0.75, Some(true))
        );
        // A zero upstream total is valid and still applied.
        assert_eq!(
            applied(
                Some(0.25),
                Some(true),
                Some(UpstreamDetails {
                    upstream_inference_cost: Some(0.0),
                    ..details()
                })
            ),
            (0.25, Some(true))
        );
    }

    #[test]
    fn a_null_upstream_total_is_derived_from_the_two_parts() {
        assert_eq!(
            applied(
                Some(0.25),
                Some(true),
                Some(UpstreamDetails {
                    upstream_inference_cost: None,
                    ..details()
                })
            ),
            (0.75, Some(true))
        );
    }

    /// Both parts must be valid: a partial sum would under-report, so the whole application is
    /// abandoned and the catalog total survives.
    #[test]
    fn a_partially_reported_upstream_leaves_the_catalog_total() {
        assert_eq!(
            applied(
                Some(0.25),
                Some(true),
                Some(UpstreamDetails {
                    upstream_inference_cost: None,
                    upstream_inference_prompt_cost: Some(0.2),
                    upstream_inference_completions_cost: None,
                })
            ),
            (0.003, None)
        );
        assert_eq!(
            applied(
                Some(0.25),
                Some(true),
                Some(UpstreamDetails {
                    upstream_inference_cost: None,
                    upstream_inference_prompt_cost: Some(-1.0),
                    upstream_inference_completions_cost: Some(0.3),
                })
            ),
            (0.003, None)
        );
    }

    /// `is_byok` absent is neither branch: the original tests `=== false` and `=== true`, so a
    /// response that does not say leaves the catalog total alone even with a valid `cost`.
    #[test]
    fn an_absent_byok_flag_leaves_the_catalog_total() {
        assert_eq!(applied(Some(0.25), None, Some(details())), (0.003, None));
    }

    #[test]
    fn byok_without_details_leaves_the_catalog_total() {
        assert_eq!(applied(Some(0.25), Some(true), None), (0.003, None));
    }

    #[test]
    fn an_invalid_charge_leaves_the_catalog_total() {
        for cost in [None, Some(-1.0), Some(f64::NAN), Some(f64::INFINITY)] {
            assert_eq!(
                applied(cost, Some(false), None),
                (0.003, None),
                "cost {cost:?}"
            );
        }
    }

    #[test]
    fn an_invalid_upstream_total_leaves_the_catalog_total() {
        assert_eq!(
            applied(
                Some(0.25),
                Some(true),
                Some(UpstreamDetails {
                    upstream_inference_cost: Some(-1.0),
                    ..details()
                })
            ),
            (0.003, None)
        );
    }

    #[test]
    fn the_replacement_is_reported_by_the_return_value() {
        let mut usage = catalog();
        assert!(apply_reported_cost(
            &mut usage,
            &reported(Some(0.25), Some(false), None)
        ));
        let mut usage = catalog();
        assert!(!apply_reported_cost(
            &mut usage,
            &reported(Some(0.25), None, None)
        ));
    }

    #[test]
    fn openrouter_is_matched_by_provider_or_by_host_substring() {
        assert!(is_openrouter_model("openrouter", "https://x/v1"));
        assert!(is_openrouter_model("other", "https://openrouter.ai/api/v1"));
        assert!(!is_openrouter_model("openai", "https://api.openai.com/v1"));
    }

    /// Recorded as-is: the original uses a plain `includes`, so a lookalike host matches. Tightening
    /// this would change which models get the rule, which is not the port's decision to make.
    #[test]
    fn a_lookalike_host_matches_because_the_original_uses_a_substring() {
        assert!(is_openrouter_model(
            "other",
            "https://openrouter.ai.evil/v1"
        ));
    }
}
