// Token usage and its cost, `Usage` in `types.ts`.
//
// Both halves are required objects, not optional ones: a provider that reports no usage still emits
// the all-zero record, which is what every adapter builds (`input: 0, output: 0, …`). The optional
// members are the ones providers report inconsistently: the 1h cache-write split, the reasoning
// breakdown, and whether the total is billed or estimated.

use serde::{Deserialize, Serialize};

use crate::extra::Extra;
use crate::js_number::JsNumber;

/// Tokens consumed by one request and what they cost.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    /// Prompt tokens, including cache reads and writes.
    pub input: JsNumber,
    /// Completion tokens, including reasoning tokens.
    pub output: JsNumber,
    /// Prompt tokens served from the provider's cache.
    pub cache_read: JsNumber,
    /// Prompt tokens written to the provider's cache.
    pub cache_write: JsNumber,
    /// The part of `cache_write` written with 1h retention. Only Anthropic reports this split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write1h: Option<JsNumber>,
    /// Reasoning tokens, a subset of `output`. Absent when the provider reports no breakdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<JsNumber>,
    /// The provider's own total for the request.
    pub total_tokens: JsNumber,
    /// The cost breakdown.
    pub cost: UsageCost,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

impl Usage {
    /// The all-zero record every adapter starts from.
    #[must_use]
    pub fn zero() -> Self {
        Self::default()
    }
}

/// `Usage.cost`: catalog-derived prices and the best available total.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCost {
    /// Input cost.
    pub input: JsNumber,
    /// Output cost.
    pub output: JsNumber,
    /// Cache-read cost.
    pub cache_read: JsNumber,
    /// Cache-write cost.
    pub cache_write: JsNumber,
    /// The provider's billed total when it reports one, otherwise the catalog estimate.
    pub total: JsNumber,
    /// True when `total` is the provider's billed cost. Absent also means false, which is why the
    /// field is only written when it is `true` and never as an explicit `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_from_provider: Option<bool>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_usage_writes_every_required_field() {
        let text = serde_json::to_string(&Usage::zero()).unwrap();
        assert_eq!(
            text,
            r#"{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}}"#
        );
    }

    #[test]
    fn optional_members_appear_only_when_present() {
        let usage = Usage {
            input: JsNumber::new(1200.0),
            output: JsNumber::new(34.0),
            cache_read: JsNumber::new(1000.0),
            cache_write: JsNumber::new(0.0),
            cache_write1h: Some(JsNumber::new(0.0)),
            reasoning: Some(JsNumber::new(12.0)),
            total_tokens: JsNumber::new(1234.0),
            cost: UsageCost {
                input: JsNumber::new(0.0036),
                output: JsNumber::new(0.00051),
                cache_read: JsNumber::new(0.0003),
                cache_write: JsNumber::new(0.0),
                total: JsNumber::new(0.00411),
                total_from_provider: Some(true),
                extra: Extra::new(),
            },
            extra: Extra::new(),
        };
        assert_eq!(
            serde_json::to_string(&usage).unwrap(),
            r#"{"input":1200,"output":34,"cacheRead":1000,"cacheWrite":0,"cacheWrite1h":0,"reasoning":12,"totalTokens":1234,"cost":{"input":0.0036,"output":0.00051,"cacheRead":0.0003,"cacheWrite":0,"total":0.00411,"totalFromProvider":true}}"#
        );
    }
}
