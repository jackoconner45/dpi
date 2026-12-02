// Oracle: the prompt cache warming policy against the original's recorded answers.
//
// Every expectation in `tests/fixtures/cache_warming.json` was recorded by
// `tools/suites/ai_cache_warming.mjs`, which imports the real `cache-warming.ts`. Nothing here is a
// hand-written expectation.
//
// The decision corpus is the part that matters. `evaluateCacheWarming` compares money against a fixed
// threshold, so a port that mis-rounds, mis-selects a pricing tier or swaps the idle probability
// agrees with the original on most inputs and disagrees on a few. The fixture therefore walks five
// cost shapes (a cache-write rate, none, all-zero, an inverted rate, and a tier above 100k tokens)
// across prompt sizes that sit on both sides of the break-even, in both phases - 171 verdicts, of
// which 47 are `warm`.
//
// Three recorded details deserve their own note:
//
//   * **A zero-token prompt still has a warm cost.** The refresh sends one output token, so
//     `warmCost` is the output rate and `expectedSavings` is negative; only `economicsAvailable`
//     says the numbers mean nothing.
//   * **`missCost` is clamped at zero.** A model whose cache-write rate is *cheaper* than its
//     read rate produces a negative difference, and the original floors it.
//   * **A tier only applies above its threshold**, and it selects rates for the whole request -
//     including the output token the refresh costs.

use std::path::Path;

use dpi_ai::cache_warming::{
    CACHE_WARMING_IDLE_CONTINUATION_PROBABILITY, CACHE_WARMING_MAX_AGE_MS,
    CACHE_WARMING_MAX_IDLE_AGE_MS, CACHE_WARMING_MINIMUM_EXPECTED_SAVINGS, CacheWarmingAction,
    CacheWarmingPhase, evaluate_cache_warming, get_cache_warming_delay_ms,
    get_cache_warming_request_options, get_prompt_cache_ttl_ms, is_cache_warming_replayable,
};
use dpi_ai_core::{CancelToken, Model, RequestHooks, SimpleStreamOptions};
use serde_json::Value;

fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cache_warming.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs ai_cache_warming to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A recorded monetary figure.
///
/// The suite writes every one as `String(number)`, the shortest text that parses back to the same
/// double. `serde_json`'s default number reader is not correctly rounded (`"0.051750000000000004"`
/// becomes `0.05175`), so the text is parsed by `str::parse`, which is. That makes the comparison
/// exact: a one-ULP difference in the port's arithmetic is a failure, not noise.
fn money(value: &Value) -> f64 {
    value
        .as_str()
        .expect("a recorded number is a decimal string")
        .parse()
        .expect("a recorded number is a float")
}

/// A recorded model, read through its text so a member this port does not name stays in `extra`.
fn model(value: &Value) -> Model {
    serde_json::from_str(&value.to_string()).expect("a recorded model is a Model")
}

/// A recorded option object; `None` when the fixture recorded `undefined`.
fn options(value: &Value) -> Option<SimpleStreamOptions> {
    if value.is_null() {
        return None;
    }
    Some(serde_json::from_str(&value.to_string()).expect("a recorded option object is options"))
}

fn phase(value: &Value) -> CacheWarmingPhase {
    match value.as_str().expect("a phase name") {
        "streaming" => CacheWarmingPhase::Streaming,
        "idle" => CacheWarmingPhase::Idle,
        other => panic!("unknown phase {other}"),
    }
}

/// The fixture's numbers are exact decimals, so equality is exact; a difference this catches is a
/// difference in the arithmetic, not in float noise.
#[test]
fn constants_match_the_original() {
    let data = fixture();
    let constants = &data["constants"];
    assert_eq!(
        constants["maxAgeMs"].as_f64(),
        Some(CACHE_WARMING_MAX_AGE_MS)
    );
    assert_eq!(
        constants["maxIdleAgeMs"].as_f64(),
        Some(CACHE_WARMING_MAX_IDLE_AGE_MS)
    );
    assert_eq!(
        constants["minimumExpectedSavings"].as_f64(),
        Some(CACHE_WARMING_MINIMUM_EXPECTED_SAVINGS)
    );
    assert_eq!(
        constants["idleContinuationProbability"].as_f64(),
        Some(CACHE_WARMING_IDLE_CONTINUATION_PROBABILITY)
    );
}

#[test]
fn the_refresh_delay_matches_the_original() {
    let data = fixture();
    let cases = data["delays"].as_array().expect("delay cases");
    assert!(cases.len() > 10, "the delay corpus is not empty");
    for case in cases {
        let ttl_ms = case["ttlMs"].as_f64().expect("ttl");
        let expected = case["delayMs"].as_f64();
        assert_eq!(
            get_cache_warming_delay_ms(ttl_ms),
            expected,
            "getCacheWarmingDelayMs({ttl_ms})"
        );
    }
}

#[test]
fn the_prompt_cache_lifetime_matches_the_original() {
    let data = fixture();
    let cases = data["ttl"].as_array().expect("ttl cases");
    assert!(cases.len() > 10, "the ttl corpus is not empty");
    for case in cases {
        let model = model(&case["model"]);
        let options = options(&case["options"]);
        let expected = case["ttlMs"].as_f64();
        assert_eq!(
            get_prompt_cache_ttl_ms(&model, options.as_ref()),
            expected,
            "getPromptCacheTtlMs({})",
            case["name"].as_str().expect("a case name")
        );
    }
}

#[test]
fn replayability_matches_the_original() {
    let data = fixture();
    let cases = data["replay"].as_array().expect("replay cases");
    assert!(cases.len() > 8, "the replay corpus is not empty");
    // Both verdicts have to appear, or the corpus would not discriminate.
    let verdicts: Vec<bool> = cases
        .iter()
        .map(|case| case["replayable"].as_bool().expect("a verdict"))
        .collect();
    assert!(verdicts.iter().any(|v| *v), "no replayable case");
    assert!(verdicts.iter().any(|v| !*v), "no unreplayable case");
    for case in cases {
        let model = model(&case["model"]);
        let options = options(&case["options"]);
        assert_eq!(
            is_cache_warming_replayable(&model, options.as_ref()),
            case["replayable"].as_bool().expect("a verdict"),
            "isCacheWarmingReplayable({})",
            case["name"].as_str().expect("a case name")
        );
    }
}

#[test]
fn the_refresh_options_cap_the_output_and_replace_the_signal() {
    let data = fixture();
    let recorded = &data["requestOptions"];
    let options: SimpleStreamOptions =
        serde_json::from_str(&recorded["options"].to_string()).expect("recorded options");
    let signal = CancelToken::new();
    let hooks = RequestHooks {
        cancel: None,
        ..RequestHooks::default()
    };

    let refreshed = get_cache_warming_request_options(&options, &hooks, signal.clone());

    assert!(
        recorded["replacedSignal"].as_bool().expect("a flag"),
        "the suite recorded a replaced signal"
    );
    assert!(
        recorded["inputUnchanged"]["signalIsCaller"]
            .as_bool()
            .expect("a flag"),
        "the suite recorded an unmodified input"
    );
    // The caller's options are untouched: the original spreads rather than assigns.
    assert_eq!(
        options.max_tokens.map(dpi_ai_core::JsNumber::get),
        recorded["inputUnchanged"]["maxTokens"].as_f64()
    );
    assert_eq!(
        refreshed
            .options
            .max_retries
            .map(dpi_ai_core::JsNumber::get),
        Some(0.0)
    );
    assert_eq!(
        refreshed.options.max_tokens.map(dpi_ai_core::JsNumber::get),
        Some(1.0)
    );
    assert_eq!(refreshed.options.disable_continuation, Some(true));
    assert!(refreshed.hooks.cancel.is_some());
    assert_eq!(
        refreshed
            .hooks
            .cancel
            .as_ref()
            .map(CancelToken::is_cancelled),
        Some(false)
    );

    // Every other member survives the spread. Comparing the JSON text is what proves it: a member
    // this port dropped would be absent here.
    let expected = &recorded["refreshed"];
    let actual: Value =
        serde_json::from_str(&serde_json::to_string(&refreshed.options).expect("options"))
            .expect("options as JSON");
    for (key, value) in expected.as_object().expect("the recorded object") {
        assert_eq!(
            actual.get(key),
            Some(value),
            "option {key} after the refresh"
        );
    }
}

#[test]
fn the_warm_or_stop_decision_matches_the_original() {
    let data = fixture();
    let cases = data["decisions"].as_array().expect("decision cases");
    assert_eq!(cases.len(), 171, "the decision grid is complete");
    let mut warmed = 0usize;
    let mut stopped = 0usize;
    for case in cases {
        let cost_name = case["cost"].as_str().expect("a cost name");
        let model = model(&case["model"]);
        let prompt_tokens = case["promptTokens"].as_f64().expect("prompt tokens");
        let expected = &case["decision"];
        let decision = evaluate_cache_warming(&model, prompt_tokens, phase(&case["phase"]));
        let label = format!(
            "evaluateCacheWarming({cost_name}, {prompt_tokens}, {:?})",
            phase(&case["phase"])
        );
        assert_eq!(
            decision.warm_cost,
            money(&expected["warmCost"]),
            "{label} warmCost"
        );
        assert_eq!(
            decision.miss_cost,
            money(&expected["missCost"]),
            "{label} missCost"
        );
        assert_eq!(
            decision.continuation_probability,
            money(&expected["continuationProbability"]),
            "{label} continuationProbability"
        );
        assert_eq!(
            decision.expected_savings,
            money(&expected["expectedSavings"]),
            "{label} expectedSavings"
        );
        assert_eq!(
            decision.economics_available,
            expected["economicsAvailable"]
                .as_bool()
                .expect("economicsAvailable"),
            "{label} economicsAvailable"
        );
        let action = match expected["action"].as_str().expect("an action") {
            "warm" => CacheWarmingAction::Warm,
            "stop" => CacheWarmingAction::Stop,
            other => panic!("unknown action {other}"),
        };
        assert_eq!(decision.action, action, "{label} action");
        assert_eq!(decision.phase, phase(&expected["phase"]), "{label} phase");
        match action {
            CacheWarmingAction::Warm => warmed += 1,
            CacheWarmingAction::Stop => stopped += 1,
        }
    }
    assert_eq!((warmed, stopped), (47, 124), "the grid's verdict split");
}
