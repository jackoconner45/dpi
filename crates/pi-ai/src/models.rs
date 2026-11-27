// The model helpers a request path reads: cost, thinking-level clamping, and the base options.
//
// These are `models.ts` functions rather than `types.ts` ones, which is why they are here and not in
// `pi-ai-core`: the crate that owns the type surface deliberately carries no provider behaviour. Three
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

use pi_ai_core::json::OrderedMap;
use pi_ai_core::{
    JsNumber, Model, ModelThinkingLevel, SimpleStreamOptions, StopReason, StreamOptions,
    ThinkingLevel, Usage,
};

/// Safety tokens always left in the context window.
const CONTEXT_SAFETY_TOKENS: f64 = 4096.0;
/// The margin kept while it still leaves usable output: OpenRouter counts prose up to 12% above the
/// provider's own count, so a 15% margin covers it.
const CONTEXT_SAFETY_RATIO: f64 = 0.15;
/// Below this much room the ratio margin is dropped, so a small window still gets output.
const MIN_OUTPUT_WITH_RATIO_MARGIN: f64 = 32768.0;
const MIN_MAX_TOKENS: f64 = 1.0;
/// Tokens always left for the answer when a thinking budget shares the response ceiling.
pub const MIN_ANSWER_TOKENS: f64 = 1024.0;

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
pub fn calculate_cost(model: &Model, usage: &mut Usage) -> pi_ai_core::UsageCost {
    let input_tokens = usage.input.get() + usage.cache_read.get() + usage.cache_write.get();
    let mut rates = (
        model.cost.input.get(),
        model.cost.output.get(),
        model.cost.cache_read.get(),
        model.cost.cache_write.get(),
    );
    let mut matched_threshold = -1.0;
    for tier in model.cost.tiers.iter().flatten() {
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
    map: &pi_ai_core::ThinkingLevelMap,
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

/// `clampMaxTokensToContext`: fit `max_tokens` into the window, leaving room for the input estimate.
#[must_use]
pub fn clamp_max_tokens_to_context(
    model: &Model,
    estimated_input_tokens: f64,
    max_tokens: f64,
) -> f64 {
    if model.context_window.get() <= 0.0 {
        return max_tokens.max(MIN_MAX_TOKENS);
    }
    let window = model.context_window.get();
    let margin = CONTEXT_SAFETY_TOKENS.max((estimated_input_tokens * CONTEXT_SAFETY_RATIO).ceil());
    let mut room = window - estimated_input_tokens - margin;
    if room < MIN_OUTPUT_WITH_RATIO_MARGIN {
        room = MIN_OUTPUT_WITH_RATIO_MARGIN
            .min(window - estimated_input_tokens - CONTEXT_SAFETY_TOKENS);
    }
    max_tokens.min(room.max(MIN_MAX_TOKENS))
}

/// `clampMaxTokensToContext` as the original is called: from a transcript, not a token count.
///
/// The original's signature takes the context because that is what it estimates from; the lower-level
/// [`clamp_max_tokens_to_context`] here takes the number so it can be tested without building a
/// transcript. This wrapper is what an adapter should call.
#[must_use]
pub fn clamp_max_tokens_for_context(
    model: &Model,
    context: &pi_ai_core::TranscriptContext,
    max_tokens: f64,
) -> f64 {
    let estimated = crate::estimate::estimate_context_tokens(&context.messages).tokens;
    clamp_max_tokens_to_context(model, estimated, max_tokens)
}

/// `resolveSamplingParams`: the model's defaults, its level-specific overrides, then the request's.
///
/// Later sources win per key, and `None` when all three are empty, which is what the original returns
/// so an empty object is not written into the body.
#[must_use]
pub fn resolve_sampling_params(
    model: &Model,
    thinking_level: ModelThinkingLevel,
    request_params: Option<&pi_ai_core::JsonObject>,
) -> Option<pi_ai_core::JsonObject> {
    let effective = clamp_thinking_level(model, thinking_level);
    let level_params = model
        .sampling_params_by_thinking_level
        .as_ref()
        .and_then(|map| map.get(thinking_level_name(effective)));
    if model.sampling_params.is_none() && level_params.is_none() && request_params.is_none() {
        return None;
    }
    let mut merged = pi_ai_core::JsonObject::new();
    for source in [model.sampling_params.as_ref(), level_params, request_params]
        .into_iter()
        .flatten()
    {
        for (key, value) in source.iter_in_property_order() {
            merged.insert(key, value.clone());
        }
    }
    Some(merged)
}

/// `buildBaseOptions`: the request options a `streamSimple` call turns into.
///
/// `api_key` is the caller's, already resolved by the adapter (the original passes the provider's own
/// key when the caller supplied none, and the adapters differ in how they find it).
#[must_use]
pub fn build_base_options(
    model: &Model,
    estimated_input_tokens: f64,
    options: Option<&SimpleStreamOptions>,
    api_key: Option<String>,
) -> StreamOptions {
    let sampling_params = resolve_sampling_params(
        model,
        options
            .and_then(|options| options.reasoning)
            .map_or(ModelThinkingLevel::Off, as_model_thinking_level),
        options.and_then(|options| options.sampling_params.as_ref()),
    );
    let max_tokens = clamp_max_tokens_to_context(
        model,
        estimated_input_tokens,
        options
            .and_then(|options| options.max_tokens)
            .map_or(model.max_tokens.get(), JsNumber::get),
    );
    StreamOptions {
        api_key,
        env: options.and_then(|options| options.env.clone()),
        headers: options.and_then(|options| options.headers.clone()),
        identity: options.and_then(|options| options.identity.clone()),
        timeout_ms: options.and_then(|options| options.timeout_ms),
        max_retries: options.and_then(|options| options.max_retries),
        max_retry_delay_ms: options.and_then(|options| options.max_retry_delay_ms),
        temperature: options.and_then(|options| options.temperature),
        sampling_params,
        max_tokens: Some(JsNumber::new(max_tokens)),
        transport: options.and_then(|options| options.transport),
        cache_retention: options.and_then(|options| options.cache_retention),
        session_id: options.and_then(|options| options.session_id.clone()),
        disable_continuation: options.and_then(|options| options.disable_continuation),
        websocket_connect_timeout_ms: options
            .and_then(|options| options.websocket_connect_timeout_ms),
        metadata: options.and_then(|options| options.metadata.clone()),
        extra: pi_ai_core::Extra::new(),
    }
}

/// `clampReasoning`: drop the two levels most providers cannot express.
#[must_use]
pub fn clamp_reasoning(effort: Option<ThinkingLevel>) -> Option<ThinkingLevel> {
    match effort {
        Some(ThinkingLevel::Xhigh | ThinkingLevel::Max) => Some(ThinkingLevel::High),
        other => other,
    }
}

/// `thinkingBudgetForLevel`: the budget for a level, with custom overrides.
#[must_use]
pub fn thinking_budget_for_level(
    level: ThinkingLevel,
    custom: Option<&pi_ai_core::ThinkingBudgets>,
) -> f64 {
    let default = |level| match level {
        ThinkingLevel::Minimal => 1024.0,
        ThinkingLevel::Low => 2048.0,
        ThinkingLevel::Medium => 8192.0,
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => 16384.0,
    };
    let clamped = clamp_reasoning(Some(level)).unwrap_or(ThinkingLevel::Minimal);
    let custom_value = custom.and_then(|budgets| match clamped {
        ThinkingLevel::Minimal => budgets.minimal,
        ThinkingLevel::Low => budgets.low,
        ThinkingLevel::Medium => budgets.medium,
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => budgets.high,
    });
    custom_value.map_or_else(|| default(clamped), JsNumber::get)
}

/// `clampThinkingBudgetToAnswerRoom`: keep at least [`MIN_ANSWER_TOKENS`] free under a shared ceiling.
#[must_use]
pub fn clamp_thinking_budget_to_answer_room(thinking_budget: f64, ceiling: f64) -> f64 {
    thinking_budget.min((ceiling - MIN_ANSWER_TOKENS).max(0.0))
}

/// `adjustMaxTokensForThinking`: fit a thinking budget under a shared response ceiling.
#[must_use]
pub fn adjust_max_tokens_for_thinking(
    base_max_tokens: Option<f64>,
    model_max_tokens: f64,
    reasoning_level: ThinkingLevel,
    custom_budgets: Option<&pi_ai_core::ThinkingBudgets>,
) -> (f64, f64) {
    let mut thinking_budget = thinking_budget_for_level(reasoning_level, custom_budgets);
    let max_tokens = match base_max_tokens {
        None => model_max_tokens,
        Some(base) => (base + thinking_budget).min(model_max_tokens),
    };
    if max_tokens <= thinking_budget {
        thinking_budget = clamp_thinking_budget_to_answer_room(thinking_budget, max_tokens);
    }
    (max_tokens, thinking_budget)
}

/// A tool set keyed by name, for a caller that needs the current declarations as a map.
#[must_use]
pub fn tools_by_name(tools: &[pi_ai_core::Tool]) -> OrderedMap<String> {
    let mut map = OrderedMap::new();
    for tool in tools {
        map.insert(tool.name.clone(), tool.name.clone());
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_ai_core::model::ThinkingLevelMap;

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

    #[test]
    fn max_tokens_leave_a_fixed_margin_in_a_small_window() {
        let model = model(
            r#"{"id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":["text"],
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "reasoning":false,"contextWindow":32768,"maxTokens":16384}"#,
        );
        // 32768 - 10000 - 4096 = 18672, under the ratio floor, so the fixed margin is used and the
        // result is capped at the floor.
        assert_eq!(
            clamp_max_tokens_to_context(&model, 10000.0, 30000.0),
            18672.0
        );
        // The caller's smaller cap wins.
        assert_eq!(clamp_max_tokens_to_context(&model, 10000.0, 1000.0), 1000.0);
    }

    #[test]
    fn max_tokens_never_go_below_one() {
        let model = model(
            r#"{"id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":["text"],
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "reasoning":false,"contextWindow":4096,"maxTokens":16384}"#,
        );
        assert_eq!(clamp_max_tokens_to_context(&model, 4096.0, 1000.0), 1.0);
    }

    #[test]
    fn a_zero_window_keeps_the_requested_cap() {
        let model = model(
            r#"{"id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":["text"],
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "reasoning":false,"contextWindow":0,"maxTokens":100}"#,
        );
        assert_eq!(clamp_max_tokens_to_context(&model, 500.0, 42.0), 42.0);
    }

    #[test]
    fn sampling_params_merge_model_then_level_then_request() {
        let with_params = model(
            r#"{"id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":["text"],
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "reasoning":true,"contextWindow":1000,"maxTokens":100,
                "samplingParams":{"top_p":1,"top_k":5},
                "samplingParamsByThinkingLevel":{"high":{"top_k":40}}}"#,
        );
        let request: pi_ai_core::JsonObject =
            serde_json::from_str(r#"{"top_k":7,"seed":1}"#).expect("json");
        let merged =
            resolve_sampling_params(&with_params, ModelThinkingLevel::High, Some(&request))
                .expect("merged");
        assert_eq!(
            serde_json::to_string(&merged).unwrap(),
            r#"{"top_p":1,"top_k":7,"seed":1}"#
        );
        // With no source at all the result is `None`, so the body carries no `samplingParams` key.
        let bare = model(
            r#"{"id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":["text"],
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "reasoning":false,"contextWindow":1000,"maxTokens":100}"#,
        );
        assert_eq!(
            resolve_sampling_params(&bare, ModelThinkingLevel::Off, None),
            None
        );
    }

    #[test]
    fn thinking_budgets_default_and_clamp() {
        assert_eq!(
            thinking_budget_for_level(ThinkingLevel::Medium, None),
            8192.0
        );
        // `xhigh` is not a budget of its own; it uses `high`'s.
        assert_eq!(
            thinking_budget_for_level(ThinkingLevel::Xhigh, None),
            16384.0
        );
        let custom: pi_ai_core::ThinkingBudgets =
            serde_json::from_str(r#"{"high":32000}"#).expect("budgets");
        assert_eq!(
            thinking_budget_for_level(ThinkingLevel::High, Some(&custom)),
            32000.0
        );
        assert_eq!(clamp_thinking_budget_to_answer_room(2000.0, 2048.0), 1024.0);
        assert_eq!(clamp_thinking_budget_to_answer_room(500.0, 2048.0), 500.0);
    }

    #[test]
    fn adjusting_max_tokens_fits_the_budget_under_the_ceiling() {
        // No explicit cap: the model's ceiling is used, and a budget that equals it leaves only the
        // answer room, because `maxTokens <= thinkingBudget` triggers the clamp.
        assert_eq!(
            adjust_max_tokens_for_thinking(None, 16384.0, ThinkingLevel::High, None),
            (16384.0, 16384.0 - 1024.0)
        );
        // A ceiling above the budget keeps the whole budget.
        assert_eq!(
            adjust_max_tokens_for_thinking(None, 64000.0, ThinkingLevel::High, None),
            (64000.0, 16384.0)
        );
        // An explicit cap is raised by the budget, up to the model's ceiling.
        assert_eq!(
            adjust_max_tokens_for_thinking(Some(2000.0), 100000.0, ThinkingLevel::Low, None),
            (4048.0, 2048.0)
        );
        // A ceiling below the budget leaves only the answer room.
        assert_eq!(
            adjust_max_tokens_for_thinking(Some(100.0), 1500.0, ThinkingLevel::Low, None),
            (1500.0, 1500.0 - 1024.0)
        );
    }
}
