// The model helpers a request path reads: cost, thinking-level clamping, and the base options.
//
// These are `models.ts` functions rather than `types.ts` ones, which is why they are here and not in
// `dpi-ai-core`: the crate that owns the type surface deliberately carries no provider behaviour. Three
// of them decide what a request *is*, so they are reproduced exactly:
//
//   * **`calculateCost`** prices a finished response. A tier applies when the request's total input
//     (`input + cacheRead + cacheWrite`) exceeds its threshold, and the *highest* matching threshold
//     wins for the whole request. Anthropic bills a 1h cache write at twice the input rate, which is
//     why `cacheWrite1h` is subtracted from the short-write count.
//   * **`clampThinkingLevel`** maps a requested level onto the levels the model actually offers. A
//     model without reasoning has only `off`; `xhigh` and `max` exist only when the model's
//     `thinkingLevelMap` names them. A request for a missing level walks *up* first, then down, which
//     is why asking a `medium` model for `high` yields `medium` rather than `low`.
//   * **`buildBaseOptions`** clamps `maxTokens` to the context window, leaving room for the input
//     estimate to be low. This is what an adapter's `streamSimple` sends, so a wrong clamp is a wrong
//     `max_tokens` on every simple call.

use dpi_ai_core::json::OrderedMap;
use dpi_ai_core::{JsNumber, Model, ModelThinkingLevel, StopReason, ThinkingLevel, Usage};

pub use crate::simple_options::{
    DEFAULT_THINKING_BUDGETS, MIN_ANSWER_TOKENS, adjust_max_tokens_for_thinking,
    build_base_options, clamp_max_tokens_for_context, clamp_max_tokens_to_context, clamp_reasoning,
    clamp_thinking_budget_to_answer_room, resolve_sampling_params, thinking_budget_for_level,
};

/// The thinking levels, weakest first. The order is what `clampThinkingLevel` walks.
const EXTENDED_THINKING_LEVELS: [ModelThinkingLevel; 7] = [
    ModelThinkingLevel::Off,
    ModelThinkingLevel::Minimal,
    ModelThinkingLevel::Low,
    ModelThinkingLevel::Medium,
    ModelThinkingLevel::High,
    ModelThinkingLevel::Xhigh,
    ModelThinkingLevel::Max,
];

/// `calculateCost`: fill in a usage record's cost from the model's prices.
///
/// Returns the cost, having also written it into `usage`, because the original mutates in place.
pub fn calculate_cost(model: &Model, usage: &mut Usage) -> dpi_ai_core::UsageCost {
    calculate_cost_for(&model.cost, usage)
}

/// [`calculate_cost`] for a caller whose model is not a [`Model`] - a classifier's catalog entry, for
/// instance, which carries the same `cost` rates and tiers.
pub fn calculate_cost_for(
    cost: &dpi_ai_core::ModelCost,
    usage: &mut Usage,
) -> dpi_ai_core::UsageCost {
    let input_tokens = usage.input.get() + usage.cache_read.get() + usage.cache_write.get();
    let mut rates = (
        cost.input.get(),
        cost.output.get(),
        cost.cache_read.get(),
        cost.cache_write.get(),
    );
    let mut matched_threshold = -1.0;
    for tier in cost.tiers.iter().flatten() {
        let threshold = tier.input_tokens_above.get();
        if input_tokens > threshold && threshold > matched_threshold {
            rates = (
                tier.input.get(),
                tier.output.get(),
                tier.cache_read.get(),
                tier.cache_write.get(),
            );
            matched_threshold = threshold;
        }
    }
    // Anthropic charges 2x base input for a 1h cache write.
    let long_write = usage.cache_write1h.map_or(0.0, JsNumber::get);
    let short_write = usage.cache_write.get() - long_write;
    usage.cost.input = JsNumber::new((rates.0 / 1_000_000.0) * usage.input.get());
    usage.cost.output = JsNumber::new((rates.1 / 1_000_000.0) * usage.output.get());
    usage.cost.cache_read = JsNumber::new((rates.2 / 1_000_000.0) * usage.cache_read.get());
    usage.cost.cache_write =
        JsNumber::new((rates.3 * short_write + rates.0 * 2.0 * long_write) / 1_000_000.0);
    usage.cost.total = JsNumber::new(
        usage.cost.input.get()
            + usage.cost.output.get()
            + usage.cost.cache_read.get()
            + usage.cost.cache_write.get(),
    );
    usage.cost.total_from_provider = Some(false);
    usage.cost.clone()
}

/// `getSupportedThinkingLevels`: the levels a model offers, weakest first.
#[must_use]
pub fn supported_thinking_levels(model: &Model) -> Vec<ModelThinkingLevel> {
    if !model.reasoning {
        return vec![ModelThinkingLevel::Off];
    }
    EXTENDED_THINKING_LEVELS
        .iter()
        .copied()
        .filter(|level| {
            let Some(map) = &model.thinking_level_map else {
                // No map: every level up to `high` exists, and the extended ones do not.
                return !matches!(level, ModelThinkingLevel::Xhigh | ModelThinkingLevel::Max);
            };
            let mapped = thinking_level_entry(map, *level);
            match mapped {
                // `null` hides the level.
                Some(None) => false,
                // `xhigh` and `max` exist only when the map names them.
                _ if matches!(level, ModelThinkingLevel::Xhigh | ModelThinkingLevel::Max) => {
                    mapped.is_some()
                }
                _ => true,
            }
        })
        .collect()
}

/// The map entry for a level: `None` when absent, `Some(None)` when explicitly `null`.
fn thinking_level_entry(
    map: &dpi_ai_core::ThinkingLevelMap,
    level: ModelThinkingLevel,
) -> Option<Option<String>> {
    match level {
        ModelThinkingLevel::Off => map.off.clone(),
        ModelThinkingLevel::Minimal => map.minimal.clone(),
        ModelThinkingLevel::Low => map.low.clone(),
        ModelThinkingLevel::Medium => map.medium.clone(),
        ModelThinkingLevel::High => map.high.clone(),
        ModelThinkingLevel::Xhigh => map.xhigh.clone(),
        ModelThinkingLevel::Max => map.max.clone(),
    }
}

/// `clampThinkingLevel`: the nearest level the model offers.
#[must_use]
pub fn clamp_thinking_level(model: &Model, level: ModelThinkingLevel) -> ModelThinkingLevel {
    let available = supported_thinking_levels(model);
    if available.contains(&level) {
        return level;
    }
    let Some(requested) = EXTENDED_THINKING_LEVELS
        .iter()
        .position(|entry| *entry == level)
    else {
        return available
            .first()
            .copied()
            .unwrap_or(ModelThinkingLevel::Off);
    };
    // Walk up first (a request for more reasoning degrades to the nearest stronger level), then down.
    for candidate in &EXTENDED_THINKING_LEVELS[requested..] {
        if available.contains(candidate) {
            return *candidate;
        }
    }
    for candidate in EXTENDED_THINKING_LEVELS[..requested].iter().rev() {
        if available.contains(candidate) {
            return *candidate;
        }
    }
    available
        .first()
        .copied()
        .unwrap_or(ModelThinkingLevel::Off)
}

/// The wire name of a model thinking level.
#[must_use]
pub fn thinking_level_name(level: ModelThinkingLevel) -> &'static str {
    match level {
        ModelThinkingLevel::Off => "off",
        ModelThinkingLevel::Minimal => "minimal",
        ModelThinkingLevel::Low => "low",
        ModelThinkingLevel::Medium => "medium",
        ModelThinkingLevel::High => "high",
        ModelThinkingLevel::Xhigh => "xhigh",
        ModelThinkingLevel::Max => "max",
    }
}

/// The wire name of a requested thinking level.
#[must_use]
pub fn requested_thinking_level_name(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

/// A requested level as the model-level value, which adds `off`.
#[must_use]
pub fn as_model_thinking_level(level: ThinkingLevel) -> ModelThinkingLevel {
    match level {
        ThinkingLevel::Minimal => ModelThinkingLevel::Minimal,
        ThinkingLevel::Low => ModelThinkingLevel::Low,
        ThinkingLevel::Medium => ModelThinkingLevel::Medium,
        ThinkingLevel::High => ModelThinkingLevel::High,
        ThinkingLevel::Xhigh => ModelThinkingLevel::Xhigh,
        ThinkingLevel::Max => ModelThinkingLevel::Max,
    }
}

/// The thinking level a message's `stopReason` implies for cost accounting; unused levels are `off`.
///
/// The original reads `thinkingLevel` off the message. This helper exists for a caller that has a
/// `StopReason` and wants the same fallback the adapters use when a response never set one.
#[must_use]
pub fn should_count_thinking(stop_reason: StopReason) -> bool {
    !matches!(stop_reason, StopReason::Error | StopReason::Aborted)
}

/// A tool set keyed by name, for a caller that needs the current declarations as a map.
#[must_use]
pub fn tools_by_name(tools: &[dpi_ai_core::Tool]) -> OrderedMap<String> {
    let mut map = OrderedMap::new();
    for tool in tools {
        map.insert(tool.name.clone(), tool.name.clone());
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::model::ThinkingLevelMap;

    fn model(json: &str) -> Model {
        serde_json::from_str(json).expect("model")
    }

    fn usage(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Usage {
        Usage {
            input: JsNumber::new(input),
            output: JsNumber::new(output),
            cache_read: JsNumber::new(cache_read),
            cache_write: JsNumber::new(cache_write),
            total_tokens: JsNumber::new(input + output + cache_read + cache_write),
            ..Usage::zero()
        }
    }

    fn priced(tiers: &str) -> Model {
        model(&format!(
            r#"{{"id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":["text"],
                "cost":{{"input":3,"output":15,"cacheRead":0.3,"cacheWrite":3.75{tiers}}},
                "reasoning":true,"contextWindow":200000,"maxTokens":64000}}"#
        ))
    }

    #[test]
    fn cost_uses_the_base_rates() {
        let model = priced("");
        let mut record = usage(1_000_000.0, 100_000.0, 0.0, 0.0);
        let cost = calculate_cost(&model, &mut record);
        assert_eq!(cost.input.get(), 3.0);
        assert_eq!(cost.output.get(), 1.5);
        assert_eq!(cost.total.get(), 4.5);
        assert_eq!(cost.total_from_provider, Some(false));
    }

    #[test]
    fn a_tier_applies_to_the_whole_request_above_its_threshold() {
        let model = priced(
            r#","tiers":[{"inputTokensAbove":200000,"input":6,"output":22.5,"cacheRead":0.6,"cacheWrite":4.5}]"#,
        );
        // At the threshold the base rate still applies (`>` not `>=`).
        let mut at = usage(200_000.0, 0.0, 0.0, 0.0);
        assert_eq!(calculate_cost(&model, &mut at).input.get(), 0.6);
        // Above it the tier's input rate applies to every input token. The float matches what
        // JavaScript's `(6 / 1000000) * 200001` gives, last bit included.
        let mut above = usage(200_001.0, 0.0, 0.0, 0.0);
        assert_eq!(
            calculate_cost(&model, &mut above).input.get(),
            (6.0 / 1_000_000.0) * 200_001.0
        );
    }

    #[test]
    fn cache_reads_and_writes_count_as_input_for_tier_selection() {
        let model = priced(
            r#","tiers":[{"inputTokensAbove":1000,"input":9,"output":1,"cacheRead":1,"cacheWrite":1}]"#,
        );
        let mut record = usage(100.0, 0.0, 900.0, 100.0);
        // 1100 total input, so the tier applies.
        assert_eq!(calculate_cost(&model, &mut record).input.get(), 0.0009);
    }

    #[test]
    fn a_one_hour_cache_write_costs_double_the_input_rate() {
        let model = priced("");
        let mut record = usage(0.0, 0.0, 0.0, 1_000_000.0);
        record.cache_write1h = Some(JsNumber::new(1_000_000.0));
        let cost = calculate_cost(&model, &mut record);
        // No short write, so the long write's rate (2 x 3) applies alone.
        assert_eq!(cost.cache_write.get(), 6.0);
    }

    #[test]
    fn a_model_without_reasoning_offers_only_off() {
        let model = model(
            r#"{"id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":["text"],
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "reasoning":false,"contextWindow":1000,"maxTokens":100}"#,
        );
        assert_eq!(
            supported_thinking_levels(&model),
            vec![ModelThinkingLevel::Off]
        );
        assert_eq!(
            clamp_thinking_level(&model, ModelThinkingLevel::High),
            ModelThinkingLevel::Off
        );
    }

    #[test]
    fn a_reasoning_model_clamps_up_then_down() {
        let model = model(
            r#"{"id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":["text"],
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "reasoning":true,"contextWindow":1000,"maxTokens":100}"#,
        );
        let levels = supported_thinking_levels(&model);
        assert_eq!(
            levels,
            vec![
                ModelThinkingLevel::Off,
                ModelThinkingLevel::Minimal,
                ModelThinkingLevel::Low,
                ModelThinkingLevel::Medium,
                ModelThinkingLevel::High
            ]
        );
        // `xhigh` is not offered, so it degrades to the strongest level there is.
        assert_eq!(
            clamp_thinking_level(&model, ModelThinkingLevel::Xhigh),
            ModelThinkingLevel::High
        );
    }

    #[test]
    fn a_map_hides_levels_and_gates_the_extended_ones() {
        let model = model(
            r#"{"id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":["text"],
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "reasoning":true,"contextWindow":1000,"maxTokens":100,
                "thinkingLevelMap":{"low":null,"xhigh":"max"}}"#,
        );
        let levels = supported_thinking_levels(&model);
        assert!(!levels.contains(&ModelThinkingLevel::Low));
        assert!(levels.contains(&ModelThinkingLevel::Xhigh));
        // Asking for the hidden `low` walks up to `medium`.
        assert_eq!(
            clamp_thinking_level(&model, ModelThinkingLevel::Low),
            ModelThinkingLevel::Medium
        );
    }

    #[test]
    fn a_hidden_level_map_with_everything_null_leaves_off() {
        let model = model(
            r#"{"id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":["text"],
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "reasoning":true,"contextWindow":1000,"maxTokens":100}"#,
        );
        let map = ThinkingLevelMap {
            off: Some(Some("off".to_string())),
            minimal: Some(None),
            low: Some(None),
            medium: Some(None),
            high: Some(None),
            ..ThinkingLevelMap::default()
        };
        let mut hidden = model.clone();
        hidden.thinking_level_map = Some(map);
        assert_eq!(
            supported_thinking_levels(&hidden),
            vec![ModelThinkingLevel::Off]
        );
    }
}
