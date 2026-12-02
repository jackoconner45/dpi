// Token and cost totals, and the per-model cost breakdown the footer shows.
//
// `usage-totals.ts` is 99 lines and three ideas:
//
//   * `UsageTotals` is a *running sum*, not a usage record: it has no per-provider splits, because the
//     footer only ever shows five numbers. Keeping it separate from `Usage` is what stops a caller from
//     mistaking a total for usage that can be re-summed.
//   * `combineUsage` keeps the optional splits only when either side reports them. That matters because
//     `cacheWrite1h` and `reasoning` are provider-specific: writing `0` for a provider that never reports
//     them would claim a breakdown it does not have.
//   * The breakdown groups by `provider/model` and puts everything unattributable - tool results, branch
//     summaries, compactions - into one `Tools/summaries` bucket, then drops empty groups and sorts by
//     cost.
//
// ## Why the input is an attribution, not a session entry
//
// The original walks `SessionEntry[]` directly. This module takes [`UsageAttribution`] instead, and the
// caller maps entries to it. The two are the same four cases, but the seam keeps the arithmetic testable
// without constructing a whole session, and it keeps this file from depending on the session store's
// shapes. `attribution_of` does the mapping for the entries this port models.

use std::collections::BTreeMap;

use dpi_ai_core::usage::{Usage, UsageCost};

use crate::core::agent_session::config::TokenTotals;
use crate::core::agent_session::seams::SessionEntry;

/// Sums two usages, keeping the optional splits when either side reports them.
///
/// `cacheWrite1h` and `reasoning` stay absent when neither side has them, so a consumer can still tell a
/// provider that reports no breakdown from one that reports zero.
#[must_use]
pub fn combine_usage(first: &Usage, second: &Usage) -> Usage {
    Usage {
        input: sum(first.input, second.input),
        output: sum(first.output, second.output),
        cache_read: sum(first.cache_read, second.cache_read),
        cache_write: sum(first.cache_write, second.cache_write),
        cache_write1h: match (first.cache_write1h, second.cache_write1h) {
            (None, None) => None,
            (a, b) => Some(sum(option_or_zero(a), option_or_zero(b))),
        },
        reasoning: match (first.reasoning, second.reasoning) {
            (None, None) => None,
            (a, b) => Some(sum(option_or_zero(a), option_or_zero(b))),
        },
        total_tokens: sum(first.total_tokens, second.total_tokens),
        cost: UsageCost {
            input: sum(first.cost.input, second.cost.input),
            output: sum(first.cost.output, second.cost.output),
            cache_read: sum(first.cost.cache_read, second.cost.cache_read),
            cache_write: sum(first.cost.cache_write, second.cost.cache_write),
            total: sum(first.cost.total, second.cost.total),
            // A sum is provider-reported only when every part is: one estimate makes the total an
            // estimate, which is what the footer's marker means.
            total_from_provider: match (
                first.cost.total_from_provider,
                second.cost.total_from_provider,
            ) {
                (Some(true), Some(true)) => Some(true),
                // Never write an explicit `false`: the field's absence already means "not from the
                // provider", and the original only ever writes `true`.
                _ => None,
            },
            extra: Default::default(),
        },
        extra: Default::default(),
    }
}

/// One summand, treating an absent split as zero when the other side has it.
fn option_or_zero(value: Option<dpi_ai_core::JsNumber>) -> dpi_ai_core::JsNumber {
    value.unwrap_or_else(|| dpi_ai_core::JsNumber::new(0.0))
}

/// Adds two numbers, preserving `-0.0` only where the original's `+` would.
fn sum(first: dpi_ai_core::JsNumber, second: dpi_ai_core::JsNumber) -> dpi_ai_core::JsNumber {
    dpi_ai_core::JsNumber::new(first.get() + second.get())
}

/// One model's share of the session's cost.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageCostBreakdownEntry {
    /// `provider/model` for attributed usage, or `Tools/summaries` for the rest.
    pub key: String,
    /// Billed cost in dollars.
    pub cost: f64,
    /// Tokens across all four counters.
    pub tokens: f64,
}

/// The key the unattributable bucket uses.
pub const TOOLS_SUMMARIES_KEY: &str = "Tools/summaries";

/// One entry's usage, attributed to whoever paid for it.
#[derive(Clone, Debug, PartialEq)]
pub enum UsageAttribution {
    /// An assistant message: `provider/model`.
    Model {
        /// The provider.
        provider: String,
        /// The model that answered, which may differ from the requested one.
        model: String,
        /// The usage.
        usage: Usage,
    },
    /// A tool result, branch summary or compaction: not attributable to a model.
    Tools {
        /// The usage.
        usage: Usage,
    },
}

impl UsageAttribution {
    /// The group this usage belongs to.
    #[must_use]
    pub fn key(&self) -> String {
        match self {
            Self::Model {
                provider, model, ..
            } => format!("{provider}/{model}"),
            Self::Tools { .. } => TOOLS_SUMMARIES_KEY.to_owned(),
        }
    }

    /// The usage being attributed.
    #[must_use]
    pub fn usage(&self) -> &Usage {
        match self {
            Self::Model { usage, .. } | Self::Tools { usage } => usage,
        }
    }
}

/// One session entry's contribution, or `None` when it carries no usage.
///
/// This is the original's four-branch walk: an assistant message, a recorded usage entry, a tool result
/// with usage, and a summary with usage.
#[must_use]
pub fn attribution_of(entry: &SessionEntry) -> Option<UsageAttribution> {
    match entry {
        SessionEntry::Message { message, .. } => {
            let dpi_agent::AgentMessage::Llm(message) = message else {
                // An app-defined entry carries no token usage.
                return None;
            };
            match message {
                dpi_ai_core::Message::Assistant(assistant) => {
                    // The response model wins over the requested one: a router may have answered with
                    // another, and the breakdown is about who actually billed.
                    let model = assistant
                        .response_model
                        .clone()
                        .unwrap_or_else(|| assistant.model.clone());
                    Some(UsageAttribution::Model {
                        provider: assistant.provider.as_str().to_owned(),
                        model,
                        usage: assistant.usage.clone(),
                    })
                }
                // A tool result's usage is the model call that produced it, which the original
                // attributes to the tools bucket rather than to a model.
                dpi_ai_core::Message::ToolResult(result) => result
                    .usage
                    .clone()
                    .map(|usage| UsageAttribution::Tools { usage }),
                dpi_ai_core::Message::System(_) | dpi_ai_core::Message::User(_) => None,
            }
        }
        SessionEntry::Usage {
            provider,
            model,
            usage,
            ..
        } => Some(UsageAttribution::Model {
            provider: provider.clone(),
            model: model.clone(),
            usage: usage.clone(),
        }),
        SessionEntry::Compaction {
            usage: Some(usage), ..
        }
        | SessionEntry::BranchSummary {
            usage: Some(usage), ..
        } => Some(UsageAttribution::Tools {
            usage: usage.clone(),
        }),
        _ => None,
    }
}

/// Groups usage by model with everything unattributable in one bucket.
///
/// A group with neither cost nor tokens is dropped, because a provider that reports zero usage for a model
/// should not claim a row; and the result is sorted by cost, descending, so the footer's widest number
/// comes first.
#[must_use]
pub fn usage_cost_breakdown(entries: &[SessionEntry]) -> Vec<UsageCostBreakdownEntry> {
    // `TokenTotals` is the original's `UsageTotals`; this module reuses the session's own type rather
    // than defining a second one with the same five fields.
    let mut totals_by_key: BTreeMap<String, TokenTotals> = BTreeMap::new();
    for entry in entries {
        let Some(attribution) = attribution_of(entry) else {
            continue;
        };
        totals_by_key
            .entry(attribution.key())
            .or_default()
            .add(attribution.usage());
    }
    let mut breakdown: Vec<UsageCostBreakdownEntry> = totals_by_key
        .into_iter()
        .map(|(key, totals)| UsageCostBreakdownEntry {
            key,
            cost: totals.cost,
            tokens: totals.total(),
        })
        .filter(|entry| entry.cost > 0.0 || entry.tokens > 0.0)
        .collect();
    // Sorted by cost, descending. A tie is broken by key so the output is deterministic, which the
    // original's sort leaves to insertion order.
    breakdown.sort_by(|a, b| {
        b.cost
            .partial_cmp(&a.cost)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.key.cmp(&b.key))
    });
    breakdown
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::JsNumber;

    fn usage(input: f64, output: f64, cost: f64) -> Usage {
        Usage {
            input: JsNumber::new(input),
            output: JsNumber::new(output),
            cache_read: JsNumber::new(0.0),
            cache_write: JsNumber::new(0.0),
            cache_write1h: None,
            reasoning: None,
            total_tokens: JsNumber::new(input + output),
            cost: UsageCost {
                input: JsNumber::new(0.0),
                output: JsNumber::new(0.0),
                cache_read: JsNumber::new(0.0),
                cache_write: JsNumber::new(0.0),
                total: JsNumber::new(cost),
                total_from_provider: None,
                extra: Default::default(),
            },
            extra: Default::default(),
        }
    }

    #[test]
    fn combining_keeps_an_optional_split_when_only_one_side_has_it() {
        let mut first = usage(1.0, 1.0, 0.0);
        first.reasoning = Some(JsNumber::new(4.0));
        let second = usage(1.0, 1.0, 0.0);
        let combined = combine_usage(&first, &second);
        // The absent side counts as zero, rather than dropping the split.
        assert_eq!(
            combined.reasoning.map(dpi_ai_core::JsNumber::get),
            Some(4.0)
        );
    }

    #[test]
    fn combining_omits_a_split_when_neither_side_has_it() {
        let combined = combine_usage(&usage(1.0, 1.0, 0.0), &usage(1.0, 1.0, 0.0));
        assert_eq!(combined.reasoning, None);
        assert_eq!(combined.cache_write1h, None);
    }

    #[test]
    fn a_combined_total_is_provider_reported_only_when_both_are() {
        let mut first = usage(1.0, 0.0, 0.0);
        let mut second = usage(1.0, 0.0, 0.0);
        first.cost.total_from_provider = Some(true);
        second.cost.total_from_provider = Some(true);
        assert_eq!(
            combine_usage(&first, &second).cost.total_from_provider,
            Some(true)
        );

        // One estimate makes the whole an estimate, and the field is left absent rather than `false`.
        second.cost.total_from_provider = None;
        assert_eq!(
            combine_usage(&first, &second).cost.total_from_provider,
            None
        );
    }

    #[test]
    fn the_breakdown_groups_by_model_and_buckets_the_rest() {
        let entries = vec![
            SessionEntry::Usage {
                id: "a".into(),
                provider: "anthropic".into(),
                model: "claude".into(),
                usage: usage(10.0, 0.0, 1.0),
            },
            SessionEntry::Usage {
                id: "b".into(),
                provider: "anthropic".into(),
                model: "claude".into(),
                usage: usage(5.0, 0.0, 0.5),
            },
            SessionEntry::Usage {
                id: "c".into(),
                provider: "openai".into(),
                model: "gpt".into(),
                usage: usage(2.0, 0.0, 0.1),
            },
        ];
        let breakdown = usage_cost_breakdown(&entries);
        assert_eq!(breakdown.len(), 2);
        // Sorted by cost, descending.
        assert_eq!(breakdown[0].key, "anthropic/claude");
        assert_eq!(breakdown[0].cost, 1.5);
        assert_eq!(breakdown[0].tokens, 15.0);
        assert_eq!(breakdown[1].key, "openai/gpt");
    }

    #[test]
    fn a_summary_with_usage_lands_in_the_tools_bucket() {
        let entries = vec![SessionEntry::BranchSummary {
            id: "s".into(),
            summary: "text".into(),
            timestamp_ms: 0.0,
            usage: Some(usage(7.0, 0.0, 0.25)),
        }];
        let breakdown = usage_cost_breakdown(&entries);
        assert_eq!(breakdown.len(), 1);
        assert_eq!(breakdown[0].key, TOOLS_SUMMARIES_KEY);
        assert_eq!(breakdown[0].cost, 0.25);
    }

    #[test]
    fn a_summary_without_usage_contributes_nothing() {
        let entries = vec![SessionEntry::BranchSummary {
            id: "s".into(),
            summary: "text".into(),
            timestamp_ms: 0.0,
            usage: None,
        }];
        assert!(usage_cost_breakdown(&entries).is_empty());
    }

    #[test]
    fn a_group_with_no_cost_and_no_tokens_is_dropped() {
        let entries = vec![SessionEntry::Usage {
            id: "a".into(),
            provider: "p".into(),
            model: "m".into(),
            usage: usage(0.0, 0.0, 0.0),
        }];
        assert!(usage_cost_breakdown(&entries).is_empty());
    }
}
