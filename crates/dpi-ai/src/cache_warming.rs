// Prompt cache warming policy: when a refresh is due, whether a request can be replayed, and whether
// a refresh pays for itself. `cache-warming.ts`.
//
// A host owns the scheduling; this module owns the numbers. Four rules decide everything:
//
//   * **A refresh is due at 90% of the entry's lifetime**, keeping at least ten seconds of margin, and
//     never for an entry that lives ten seconds or less - a shorter interval would spend more on
//     refreshes than the cache saves.
//   * **A refresh is only sent when it is expected to save money.** `warmCost` is what the refresh
//     itself costs (a cache read of the whole prompt plus one output token), `missCost` is what the
//     *next* real request would pay extra if the entry were gone, and the decision compares
//     `continuationProbability * missCost - warmCost` against a fixed threshold. While the agent is
//     running that probability is `1`; while it is idle it is the measured constant of `0.15`.
//   * **Some requests must not be replayed.** Anthropic's budget-based thinking derives
//     `budget_tokens` from `max_tokens`, so a one-token replay would key a different cache entry and
//     could still think for thousands of tokens.
//   * **Unknown economics stop warming.** With no prompt tokens or no catalog prices every cost is
//     zero, and a zero cost is not evidence that a refresh is free.
//
// ## Why the signal is not in the options
//
// `getCacheWarmingRequestOptions` spreads the request's options and overrides four members, one of
// which is `signal`. In this workspace a signal is a [`dpi_ai_core::RequestHooks`] member rather than
// an option field, so the function answers both halves: the options with their three data overrides,
// and the hooks with `cancel` replaced. Every other hook is carried over, which is what the spread
// does.

use dpi_ai_core::model::CacheRetention;
use dpi_ai_core::{JsNumber, Model, RequestHooks, SimpleStreamOptions, Usage, UsageCost};

/// Whether a refresh is sent (`warm`) or warming ends until the next real request (`stop`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheWarmingAction {
    /// Send the refresh.
    Warm,
    /// End warming.
    Stop,
}

impl CacheWarmingAction {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warm => "warm",
            Self::Stop => "stop",
        }
    }
}

/// `"streaming"` while the agent run that sent the request is still active; `"idle"` after it
/// settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheWarmingPhase {
    /// The run that wrote the cache entry is still going.
    Streaming,
    /// The run settled; only a later prompt continues the conversation.
    Idle,
}

impl CacheWarmingPhase {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Streaming => "streaming",
            Self::Idle => "idle",
        }
    }
}

/// Inputs and outcome of one warm-or-stop decision, `CacheWarmingDecision`.
///
/// Serialising this writes the object an extension handler receives, which is why it is a wire type
/// and not a private result: the extension reads `warmCost`, `missCost` and `action` from it.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheWarmingDecision {
    /// Which phase the decision was made in.
    pub phase: CacheWarmingPhase,
    /// Price of this refresh: a cache read of the prompt plus one output token.
    pub warm_cost: f64,
    /// Extra price of the next real request if the cache entry is lost.
    pub miss_cost: f64,
    /// Estimated chance that a real request arrives before the entry expires.
    pub continuation_probability: f64,
    /// `continuationProbability * missCost - warmCost`.
    pub expected_savings: f64,
    /// False when the prompt size or the model's prices are unknown.
    pub economics_available: bool,
    /// `warm` when `expectedSavings` is at least [`CACHE_WARMING_MINIMUM_EXPECTED_SAVINGS`].
    pub action: CacheWarmingAction,
}

/// Streaming warming never continues past this long after the real request that started it.
pub const CACHE_WARMING_MAX_AGE_MS: f64 = 60.0 * 60_000.0;

/// Idle warming uses a shorter horizon because continuation estimates become less reliable with age.
pub const CACHE_WARMING_MAX_IDLE_AGE_MS: f64 = 30.0 * 60_000.0;

/// A refresh is sent only when it is expected to save at least this many dollars.
pub const CACHE_WARMING_MINIMUM_EXPECTED_SAVINGS: f64 = 0.05;

/// Chance that a real request arrives before the cache entry expires while the agent sits idle.
///
/// Measured from dpi's own usage; per-session estimates were not better than this constant.
pub const CACHE_WARMING_IDLE_CONTINUATION_PROBABILITY: f64 = 0.15;

/// `getCacheWarmingDelayMs`: refresh at 90% of the TTL while preserving at least ten seconds of
/// margin.
///
/// `None` for a lifetime of ten seconds or less, where no interval both refreshes and saves.
#[must_use]
pub fn get_cache_warming_delay_ms(ttl_ms: f64) -> Option<f64> {
    if ttl_ms <= 10_000.0 {
        return None;
    }
    let ninety_percent = ttl_ms * 0.9;
    let minus_margin = ttl_ms - 10_000.0;
    let delay = if ninety_percent < minus_margin {
        ninety_percent
    } else {
        minus_margin
    };
    // `Math.max(1, Math.floor(...))`: a fractional lifetime still yields at least one millisecond,
    // and a non-finite lifetime stays non-finite because `Math.max` propagates `NaN`.
    let floored = delay.floor();
    Some(if floored.is_nan() || floored > 1.0 {
        floored
    } else {
        1.0
    })
}

/// `getPromptCacheTtlMs`: the lifetime of the prompt cache entry a request writes, from the model's
/// `promptCache` tier for the retention the request used.
///
/// `None` when the model has no lifetime for that tier or caching is off.
#[must_use]
pub fn get_prompt_cache_ttl_ms(
    model: &Model,
    options: Option<&SimpleStreamOptions>,
) -> Option<f64> {
    let retention = match options.and_then(|options| options.cache_retention) {
        Some(retention) => Some(retention),
        // The legacy opt-in only ever selects the long tier; anything else is the short one.
        None => {
            let env = options.and_then(|options| options.env.as_ref());
            if crate::dpi_messages::provider_env_value("DPI_CACHE_RETENTION", env).as_deref()
                == Some("long")
            {
                Some(CacheRetention::Long)
            } else {
                Some(CacheRetention::Short)
            }
        }
    };
    let retention = retention?;
    if retention == CacheRetention::None {
        return None;
    }
    let cache = model.prompt_cache.as_ref()?;
    let seconds = match retention {
        CacheRetention::None => None,
        CacheRetention::Short => cache.short,
        CacheRetention::Long => cache.long,
    }?;
    Some(seconds.get() * 1000.0)
}

/// `isCacheWarmingReplayable`: whether replaying the request with a one-token output cap leaves its
/// cache entry untouched.
///
/// Anthropic's budget-based thinking derive `budget_tokens` from `max_tokens`, so a replay would get
/// a different budget - which Anthropic keys the message cache on - and the model could still think
/// for thousands of tokens. Only a model whose compat forces adaptive thinking is safe to replay,
/// and only when the request asked for reasoning at all.
#[must_use]
pub fn is_cache_warming_replayable(model: &Model, options: Option<&SimpleStreamOptions>) -> bool {
    let asks_for_reasoning = options.is_some_and(|options| options.reasoning.is_some());
    if !asks_for_reasoning || model.api.as_str() != "anthropic-messages" {
        return true;
    }
    model
        .compat
        .as_ref()
        .and_then(|compat| compat.get("forceAdaptiveThinking"))
        .and_then(|value| value.as_bool())
        == Some(true)
}

/// A refresh's request: the options and the hooks, because a signal lives with the hooks here.
#[derive(Clone, Debug)]
pub struct CacheWarmingRequestOptions {
    /// The request's own options, capped at one output token and without retries.
    pub options: SimpleStreamOptions,
    /// The request's own hooks, with `cancel` replaced by the refresh's signal.
    pub hooks: RequestHooks,
}

/// `getCacheWarmingRequestOptions`: the options of a refresh - the request's own, capped at one
/// output token, without retries, and without replacing the conversation's provider thread state.
///
/// The refresh repeats the last request, so it must not record continuation state; that is what
/// `disableContinuation` decides. `signal` is the hook member the original also overrides.
#[must_use]
pub fn get_cache_warming_request_options(
    options: &SimpleStreamOptions,
    hooks: &RequestHooks,
    signal: dpi_ai_core::CancelToken,
) -> CacheWarmingRequestOptions {
    let mut options = options.clone();
    options.max_tokens = Some(JsNumber::new(1.0));
    options.disable_continuation = Some(true);
    options.max_retries = Some(JsNumber::new(0.0));
    let mut hooks = hooks.clone();
    hooks.cancel = Some(signal);
    CacheWarmingRequestOptions { options, hooks }
}

/// `evaluateCacheWarming`: decide whether refreshing the cache entry of a `prompt_tokens`-token
/// request pays for itself in `phase`.
#[must_use]
pub fn evaluate_cache_warming(
    model: &Model,
    prompt_tokens: f64,
    phase: CacheWarmingPhase,
) -> CacheWarmingDecision {
    let cache_hit_cost = price(
        model,
        &Price {
            cache_read: prompt_tokens,
            ..Price::default()
        },
    );
    // A provider that reports a cache-write price bills the miss as a write; one that does not
    // bills it as plain input.
    let cache_miss_cost = if model.cost.cache_write.get() > 0.0 {
        price(
            model,
            &Price {
                cache_write: prompt_tokens,
                ..Price::default()
            },
        )
    } else {
        price(
            model,
            &Price {
                input: prompt_tokens,
                ..Price::default()
            },
        )
    };
    let warm_cost = price(
        model,
        &Price {
            cache_read: prompt_tokens,
            output: 1.0,
            ..Price::default()
        },
    );
    let miss_cost = {
        let difference = cache_miss_cost - cache_hit_cost;
        if difference > 0.0 { difference } else { 0.0 }
    };
    let continuation_probability = match phase {
        CacheWarmingPhase::Idle => CACHE_WARMING_IDLE_CONTINUATION_PROBABILITY,
        CacheWarmingPhase::Streaming => 1.0,
    };
    let economics_available =
        prompt_tokens > 0.0 && (cache_hit_cost > 0.0 || cache_miss_cost > 0.0);
    let expected_savings = continuation_probability * miss_cost - warm_cost;
    CacheWarmingDecision {
        phase,
        warm_cost,
        miss_cost,
        continuation_probability,
        expected_savings,
        economics_available,
        action: if expected_savings >= CACHE_WARMING_MINIMUM_EXPECTED_SAVINGS {
            CacheWarmingAction::Warm
        } else {
            CacheWarmingAction::Stop
        },
    }
}

/// The four token classes `price` can bill, all zero unless a caller sets one.
#[derive(Clone, Copy, Debug, Default)]
struct Price {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}

/// The dollars one token basket costs under `model`'s catalog prices, `price`.
///
/// `calculateCost` is the one place tier selection and the 1h write rate are decided, so the basket
/// is priced through it rather than by repeating the rates here.
fn price(model: &Model, tokens: &Price) -> f64 {
    let mut usage = Usage {
        input: JsNumber::new(tokens.input),
        output: JsNumber::new(tokens.output),
        cache_read: JsNumber::new(tokens.cache_read),
        cache_write: JsNumber::new(tokens.cache_write),
        cache_write1h: None,
        reasoning: None,
        total_tokens: JsNumber::new(0.0),
        cost: UsageCost::default(),
        extra: dpi_ai_core::Extra::new(),
    };
    crate::models::calculate_cost(model, &mut usage).total.get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::{Api, ModelCost, ModelPromptCache, ProviderId};

    fn model() -> Model {
        Model {
            id: "m".into(),
            name: "M".into(),
            api: Api::from("anthropic-messages"),
            provider: ProviderId::from("anthropic"),
            base_url: "https://example.test".into(),
            cost: ModelCost {
                input: JsNumber::new(15.0),
                output: JsNumber::new(75.0),
                cache_read: JsNumber::new(1.5),
                cache_write: JsNumber::new(18.75),
                tiers: None,
                extra: dpi_ai_core::Extra::new(),
            },
            reasoning: true,
            prompt_cache: Some(ModelPromptCache {
                short: Some(JsNumber::new(300.0)),
                long: Some(JsNumber::new(3600.0)),
                extra: dpi_ai_core::Extra::new(),
            }),
            context_window: JsNumber::new(200_000.0),
            max_tokens: JsNumber::new(8192.0),
            ..Model::default()
        }
    }

    #[test]
    fn a_short_lifetime_has_no_refresh_interval() {
        assert_eq!(get_cache_warming_delay_ms(10_000.0), None);
        assert_eq!(get_cache_warming_delay_ms(9_999.0), None);
        assert_eq!(get_cache_warming_delay_ms(300_000.0), Some(270_000.0));
        assert_eq!(get_cache_warming_delay_ms(60_000.0), Some(50_000.0));
    }

    #[test]
    fn the_retention_tier_decides_the_lifetime() {
        let model = model();
        assert_eq!(get_prompt_cache_ttl_ms(&model, None), Some(300_000.0));
        let long = SimpleStreamOptions {
            cache_retention: Some(CacheRetention::Long),
            ..SimpleStreamOptions::default()
        };
        assert_eq!(
            get_prompt_cache_ttl_ms(&model, Some(&long)),
            Some(3_600_000.0)
        );
        let none = SimpleStreamOptions {
            cache_retention: Some(CacheRetention::None),
            ..SimpleStreamOptions::default()
        };
        assert_eq!(get_prompt_cache_ttl_ms(&model, Some(&none)), None);
    }

    #[test]
    fn a_reasoning_request_needs_adaptive_thinking_to_be_replayable() {
        let mut model = model();
        let reasoning = SimpleStreamOptions {
            reasoning: Some(dpi_ai_core::ThinkingLevel::Medium),
            ..SimpleStreamOptions::default()
        };
        assert!(!is_cache_warming_replayable(&model, Some(&reasoning)));
        assert!(is_cache_warming_replayable(&model, None));
        let mut compat = dpi_ai_core::json::JsonObject::new();
        compat.insert("forceAdaptiveThinking", true);
        model.compat = Some(compat);
        assert!(is_cache_warming_replayable(&model, Some(&reasoning)));
    }

    #[test]
    fn an_empty_prompt_has_no_economics() {
        let decision = evaluate_cache_warming(&model(), 0.0, CacheWarmingPhase::Streaming);
        assert!(!decision.economics_available);
        assert_eq!(decision.action, CacheWarmingAction::Stop);
    }

    #[test]
    fn a_large_prompt_is_worth_warming() {
        let decision = evaluate_cache_warming(&model(), 100_000.0, CacheWarmingPhase::Streaming);
        assert!(decision.economics_available);
        assert_eq!(decision.continuation_probability, 1.0);
        assert_eq!(decision.action, CacheWarmingAction::Warm);
        // 100k tokens: a miss writes the cache at 18.75/M, a hit reads at 1.5/M, a warm reads plus
        // one output token at 75/M.
        assert!((decision.miss_cost - 1.725).abs() < 1e-9);
        assert!((decision.warm_cost - 0.150_075).abs() < 1e-9);
    }
}
