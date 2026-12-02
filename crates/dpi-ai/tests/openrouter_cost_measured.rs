// Every row measured from the original's `applyOpenRouterReportedCost`.
//
// Recorded from a catalog total of 0.003, by running `utils/openrouter-cost.ts` under
// `node --conditions=source`. Each row is a distinct branch or a distinct leave-alone path.
//
// The two traps, both pinned below:
//   * `is_byok: undefined` is neither branch - the original tests `=== false` then `=== true` - so an
//     absent flag leaves the catalog total even with a valid `cost`.
//   * A BYOK row whose `upstream_inference_cost` is null sums the prompt and completion parts, and
//     refuses the whole application if either part is invalid rather than summing what it has.

use dpi_ai::openrouter_cost::{ReportedCost, UpstreamDetails, apply_reported_cost};
use dpi_ai_core::{JsNumber, Usage};

fn catalog() -> Usage {
    let mut usage = Usage::zero();
    usage.cost.total = JsNumber::new(0.003);
    usage
}

fn details(total: Option<f64>, prompt: Option<f64>, completion: Option<f64>) -> UpstreamDetails {
    UpstreamDetails {
        upstream_inference_cost: total,
        upstream_inference_prompt_cost: prompt,
        upstream_inference_completions_cost: completion,
    }
}

fn applied(reported: ReportedCost) -> (f64, Option<bool>) {
    let mut usage = catalog();
    apply_reported_cost(&mut usage, &reported);
    (usage.cost.total.get(), usage.cost.total_from_provider)
}

#[test]
fn the_measured_table() {
    let rows: &[(ReportedCost, f64, Option<bool>)] = &[
        // not BYOK
        (
            ReportedCost {
                cost: Some(0.25),
                is_byok: Some(false),
                details: None,
            },
            0.25,
            Some(true),
        ),
        (
            ReportedCost {
                cost: Some(0.0),
                is_byok: Some(false),
                details: None,
            },
            0.0,
            Some(true),
        ),
        // BYOK with a reported upstream total
        (
            ReportedCost {
                cost: Some(0.25),
                is_byok: Some(true),
                details: Some(details(Some(0.5), Some(0.2), Some(0.3))),
            },
            0.75,
            Some(true),
        ),
        (
            ReportedCost {
                cost: Some(0.25),
                is_byok: Some(true),
                details: Some(details(Some(0.0), Some(0.2), Some(0.3))),
            },
            0.25,
            Some(true),
        ),
        // BYOK with a null upstream total: prompt + completion
        (
            ReportedCost {
                cost: Some(0.25),
                is_byok: Some(true),
                details: Some(details(None, Some(0.2), Some(0.3))),
            },
            0.75,
            Some(true),
        ),
        // BYOK, null upstream, completion invalid -> abandoned
        (
            ReportedCost {
                cost: Some(0.25),
                is_byok: Some(true),
                details: Some(details(None, Some(0.2), None)),
            },
            0.003,
            None,
        ),
        // leave-alone paths
        (
            ReportedCost {
                cost: None,
                is_byok: Some(false),
                details: None,
            },
            0.003,
            None,
        ),
        (
            ReportedCost {
                cost: Some(0.25),
                is_byok: None,
                details: Some(details(Some(0.5), Some(0.2), Some(0.3))),
            },
            0.003,
            None,
        ),
        (
            ReportedCost {
                cost: Some(0.25),
                is_byok: Some(true),
                details: None,
            },
            0.003,
            None,
        ),
        (
            ReportedCost {
                cost: Some(0.25),
                is_byok: Some(true),
                details: Some(details(Some(-1.0), Some(0.2), Some(0.3))),
            },
            0.003,
            None,
        ),
        (
            ReportedCost {
                cost: Some(-1.0),
                is_byok: Some(false),
                details: None,
            },
            0.003,
            None,
        ),
        (
            ReportedCost {
                cost: Some(f64::NAN),
                is_byok: Some(false),
                details: None,
            },
            0.003,
            None,
        ),
    ];
    for (index, (reported, total, from_provider)) in rows.iter().enumerate() {
        assert_eq!(
            applied(reported.clone()),
            (*total, *from_provider),
            "row {index}: {reported:?}"
        );
    }
}
