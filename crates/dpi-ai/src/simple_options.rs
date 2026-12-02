// The shared option builders every adapter's `streamSimple` path uses: `api/simple-options.ts`.
//
// Two of these decide what a simple request *is*, so a wrong answer is a wrong `max_tokens` or a
// missing sampling parameter on every simple call:
//
//   * **`clampMaxTokensToContext`** fits the output cap into the window with a margin for the input
//     estimate being low. The 15% margin covers OpenRouter's tokenizer counting prose up to 12% above
//     the provider's own count; below 32k of room it is dropped, because a small window (a 32k local
//     model) would otherwise get no output at all.
//   * **`resolveSamplingParams`** merges the model's defaults, its level-specific overrides and the
//     request's params, later sources winning per key, and answers `None` when all three are empty so
//     an empty object is never written into a body.
//
// Moved here from `models.rs`, where an earlier turn landed them: `simple-options.ts` is their
// original module, `models.ts` is not, and the adapter call sites still reach them through
// `crate::models::…` because that module re-exports this one (one spelling, one implementation).

use dpi_ai_core::{
    JsNumber, Model, ModelThinkingLevel, SimpleStreamOptions, StreamOptions, ThinkingLevel,
};

use crate::models::{as_model_thinking_level, clamp_thinking_level, thinking_level_name};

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

/// `DEFAULT_THINKING_BUDGETS`: the budget each level gets when the caller names none.
///
/// `xhigh` and `max` are not in the table because `clampReasoning` folds them into `high`, so a
/// budget for them is never read.
pub const DEFAULT_THINKING_BUDGETS: &[(ThinkingLevel, f64)] = &[
    (ThinkingLevel::Minimal, 1024.0),
    (ThinkingLevel::Low, 2048.0),
    (ThinkingLevel::Medium, 8192.0),
    (ThinkingLevel::High, 16384.0),
];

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
    context: &dpi_ai_core::TranscriptContext,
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
    request_params: Option<&dpi_ai_core::JsonObject>,
) -> Option<dpi_ai_core::JsonObject> {
    let effective = clamp_thinking_level(model, thinking_level);
    let level_params = model
        .sampling_params_by_thinking_level
        .as_ref()
        .and_then(|map| map.get(thinking_level_name(effective)));
    if model.sampling_params.is_none() && level_params.is_none() && request_params.is_none() {
        return None;
    }
    let mut merged = dpi_ai_core::JsonObject::new();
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
        extra: dpi_ai_core::Extra::new(),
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
    custom: Option<&dpi_ai_core::ThinkingBudgets>,
) -> f64 {
    let default = |level| {
        DEFAULT_THINKING_BUDGETS
            .iter()
            .find(|(known, _)| *known == level)
            .map_or(16384.0, |(_, budget)| *budget)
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
    custom_budgets: Option<&dpi_ai_core::ThinkingBudgets>,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn model(json: &str) -> Model {
        serde_json::from_str(json).expect("model")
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
        let request: dpi_ai_core::JsonObject =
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
        let custom: dpi_ai_core::ThinkingBudgets =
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
