// `summarizeEvalObservations` and `formatEvalComparisonReport`, mirroring `packages/evals/src/report.ts`.
//
// Expectations come from `tests/fixtures/evals_report.json`, recorded from the original:
//
//   node tools/suites/evals_report.mjs crates/dpi-evals/tests/fixtures/evals_report.json

mod support;

use dpi_evals::plan::DocumentationVariant;
use dpi_evals::report::{
    EvalMetrics, EvalObservation, EvalOutcome, EvalRunIdentity, format_eval_comparison_report,
    summarize_eval_observations,
};
use serde_json::{Value, json};
use support::fixture;

fn variant(name: &str) -> DocumentationVariant {
    match name {
        "with_docs" => DocumentationVariant::WithDocs,
        other => {
            assert_eq!(other, "without_docs");
            DocumentationVariant::WithoutDocs
        }
    }
}

fn metric(value: &Value, name: &str) -> Option<f64> {
    value.get(name).and_then(Value::as_f64)
}

fn identity(value: &Value) -> EvalRunIdentity {
    EvalRunIdentity {
        eval_set: value["evalSet"].as_str().unwrap().to_string(),
        case_id: value["caseId"].as_str().unwrap().to_string(),
        variant: variant(value["variant"].as_str().unwrap()),
        model: value["model"].as_str().unwrap().to_string(),
        run_number: value["runNumber"].as_u64().unwrap() as u32,
    }
}

fn observation(value: &Value) -> EvalObservation {
    let outcome = match value["outcome"].as_str().unwrap() {
        "scored" => EvalOutcome::Scored {
            score: value["score"].as_f64().unwrap(),
        },
        "skipped" => EvalOutcome::Skipped,
        "pending" => EvalOutcome::Pending,
        "unscored" => EvalOutcome::Unscored,
        other => {
            assert_eq!(other, "errored");
            EvalOutcome::Errored
        }
    };
    EvalObservation {
        identity: identity(value),
        metrics: EvalMetrics {
            input_tokens: metric(value, "inputTokens"),
            output_tokens: metric(value, "outputTokens"),
            cache_read_tokens: metric(value, "cacheReadTokens"),
            cache_write_tokens: metric(value, "cacheWriteTokens"),
            total_tokens: metric(value, "totalTokens"),
            tool_calls: metric(value, "toolCalls"),
            total_ms: metric(value, "totalMs"),
            estimated_cost_usd: metric(value, "estimatedCostUsd"),
        },
        outcome,
    }
}

#[test]
fn comparison_reports_match_the_original() {
    let fixture = fixture("evals_report.json");
    let digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    for (name, scenario) in fixture.as_object().unwrap() {
        if !scenario.is_object() || !scenario.get("report").is_some() {
            continue;
        }
        let expected_runs: Vec<EvalRunIdentity> = scenario["expectedRuns"]
            .as_array()
            .unwrap()
            .iter()
            .map(identity)
            .collect();
        let observations: Vec<EvalObservation> = scenario["observations"]
            .as_array()
            .unwrap()
            .iter()
            .map(observation)
            .collect();
        let report = summarize_eval_observations(digest, &expected_runs, &observations);
        assert_eq!(
            serde_json::to_value(&report).expect("report serializes"),
            scenario["report"],
            "{name}"
        );
        assert_eq!(
            json!(format_eval_comparison_report(&report)),
            scenario["text"],
            "{name} text"
        );
    }
}

#[test]
fn a_report_without_comparisons_formats_as_nothing() {
    let fixture = fixture("evals_report.json");
    assert_eq!(fixture["empty_text"], "");
    let report = summarize_eval_observations("digest", &[], &[]);
    assert!(report.comparisons.is_empty());
    assert_eq!(format_eval_comparison_report(&report), "");
    let mut observed = serde_json::to_value(&report).unwrap();
    observed["protocolDigest"] = fixture["no_observations"]["report"]["protocolDigest"].clone();
    assert_eq!(observed, fixture["no_observations"]["report"]);
}

#[test]
fn the_schema_version_and_variants_are_the_originals() {
    let fixture = fixture("evals_report.json");
    let report = &fixture["all_scored_pairs"]["report"];
    assert_eq!(report["schemaVersion"], 3);
    assert_eq!(report["control"], "without_docs");
    assert_eq!(report["treatment"], "with_docs");
    assert_eq!(
        report["protocolDigest"],
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    );
}
