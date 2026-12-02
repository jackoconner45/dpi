// Prompt-cache waste accounting: `core/cache-stats.ts`.
//
// A turn's prompt is billed in three buckets: `input`, `cacheRead` and `cacheWrite`. Everything in
// the previous turn's prompt that was not read from cache was re-billed, and this module counts how
// much. Four rules decide what counts:
//
//   * **A zero-cache turn counts only after activity was seen.** On a cache-read-only provider
//     (OpenAI-style, where writes are unreported) a turn with no cache read is a total miss; on a
//     provider that never reports caching it means nothing. The `reportedCache` flag is sticky across
//     the scan segment, which is what tells the two apart.
//   * **Per-turn misses at or below 1024 tokens are noise.** Cache breakpoints have granularity, and a
//     handful of tokens is not a miss worth showing.
//   * **A compaction or a branch summary resets the scan.** The context legitimately changed, so the
//     next prompt is new content rather than re-billed content. A model switch is **not** exempt: it
//     re-bills the whole prompt, which is exactly what a user should see.
//   * **The missed cost uses this message's own paid rate.** Missed tokens can only land in `input`
//     or `cacheWrite`, so `(cost.input + cost.cacheWrite) / (input + cacheWrite)` is the rate actually
//     paid; the cache-read rate is the fallback to the model's catalog price, divided by a million.
//
// ## Shape differences from the original
//
//   * **The entry view is this module's.** The original's `SessionEntry` union carries a usage
//     entry's `kind` (`"cache_warm"` for a warmer's entry) and its ISO `timestamp`, and the session
//     layer's view of the same entry keeps neither. [`CacheEntry`] states the four members this scan
//     reads, and [`CacheEntry::from_session_entry`] takes the stored kind, because it is a trust
//     boundary value the store holds rather than something this module can infer.
//   * **Timestamps arrive in milliseconds.** `Date.parse(entry.timestamp)` is the original's call;
//     parsing an ISO string is the store's job here, as the crate's clock convention has it. The
//     arithmetic on the result - `Math.max(0, ...)`, the idle gap - is unchanged.
//   * **The miss map is keyed by index.** The original keys by the message object's identity, which
//     Rust has no way to express for a value a caller may clone. [`collect_cache_misses`] therefore
//     answers `(entry index, miss)` pairs in scan order, which is what a transcript rebuild walks.

use std::collections::BTreeMap;

use dpi_ai_core::{AssistantMessage, JsNumber, Usage};

use crate::core::agent_session::seams::SessionEntry;

/// Prompt-cache TTL: idle gaps longer than this are worth mentioning as a likely cause of a miss.
///
/// Anthropic's default cache lifetime is five minutes.
pub const CACHE_TTL_MS: f64 = 5.0 * 60.0 * 1000.0;

/// Per-turn misses at or below this are cache breakpoint granularity, not a miss.
pub const NOISE_FLOOR_TOKENS: f64 = 1024.0;

/// A counted cache miss on a single assistant message, `CacheMiss`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CacheMiss {
    /// Prompt tokens that were in the previous turn's prompt but not read from cache.
    pub missed_tokens: f64,
    /// Extra dollars paid versus a full cache hit; `0` when pricing is unknown.
    pub missed_cost: f64,
    /// Milliseconds since the previous request, which last refreshed the cache.
    pub idle_ms: f64,
    /// Whether the model changed relative to the previous request.
    pub model_changed: bool,
}

/// Cumulative waste across a session, `CacheWasteTotals`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CacheWasteTotals {
    /// Tokens re-billed that could have been cache reads.
    pub missed_tokens: f64,
    /// The extra dollars those tokens cost.
    pub missed_cost: f64,
    /// How many misses were counted, which is the turns above the noise floor.
    pub miss_count: usize,
}

/// A minimal pricing lookup: the catalog's cache-read price, in dollars per million tokens.
///
/// `ModelRuntime::get_model` satisfies it. A provider/model the catalog does not know answers `None`,
/// which makes the read rate `0` and the miss cost the full paid rate - the original's
/// `?? 0` fallback.
pub trait ModelPriceSource {
    /// The cache-read price of one model, per million tokens.
    fn cache_read_price(&self, provider: &str, model_id: &str) -> Option<f64>;
}

impl<F> ModelPriceSource for F
where
    F: Fn(&str, &str) -> Option<f64>,
{
    fn cache_read_price(&self, provider: &str, model_id: &str) -> Option<f64> {
        self(provider, model_id)
    }
}

/// The last request the scan saw: everything in its prompt should be cached.
#[derive(Clone, Debug, PartialEq)]
pub struct PreviousRequest {
    prompt_tokens: f64,
    model_key: String,
    timestamp: f64,
    /// Sticky: some earlier request in this segment reported cache activity.
    ///
    /// It distinguishes a total miss on a cache-read-only provider from a provider that never reports
    /// caching, which is why it is carried forward rather than read per message.
    reported_cache: bool,
}

/// One entry of a session branch, in the members this scan reads.
///
/// See the module note on why the session layer's view is not enough: a usage entry's `kind` and its
/// timestamp both decide whether a turn is counted.
#[derive(Clone, Debug, PartialEq)]
pub enum CacheEntry {
    /// A transcript message.
    Message {
        /// The message, whatever role.
        ///
        /// Boxed because a transcript message is the largest entry by far and every other variant is
        /// under a quarter of its size: an unboxed message would make the whole enum 648 bytes.
        message: Box<dpi_agent::AgentMessage>,
    },
    /// A compaction boundary, which resets the scan.
    Compaction,
    /// A branch summary written by tree navigation, which resets the scan.
    BranchSummary,
    /// Usage a cache warmer recorded.
    Usage {
        /// The entry's `kind`, which decides whether it is a warmer's entry: only `cache_warm` is.
        kind: String,
        /// The provider the usage was attributed to.
        provider: String,
        /// The model id the usage was attributed to.
        model: String,
        /// When the request happened, in milliseconds since the epoch.
        timestamp_ms: f64,
        /// The usage block. Boxed for the same reason the message is.
        usage: Box<Usage>,
    },
}

/// `"cache_warm"`: the usage entry kind a warmer writes.
pub const CACHE_WARM_ENTRY_KIND: &str = "cache_warm";

impl CacheEntry {
    /// The session layer's view of one entry, given that entry's stored `kind`.
    ///
    /// `kind` matters only for a usage entry, and it is the stored record's value: a session file is a
    /// trust boundary, so this module reads what the file says rather than assuming a warmer wrote it.
    /// `timestamp_ms` is the usage entry's ISO `timestamp` already parsed, which is the store's job.
    #[must_use]
    pub fn from_session_entry(
        entry: &SessionEntry,
        kind: Option<&str>,
        timestamp_ms: f64,
    ) -> Option<Self> {
        match entry {
            SessionEntry::Message { message, .. } => Some(CacheEntry::Message {
                message: Box::new(message.clone()),
            }),
            SessionEntry::Compaction { .. } => Some(CacheEntry::Compaction),
            SessionEntry::BranchSummary { .. } => Some(CacheEntry::BranchSummary),
            SessionEntry::Usage {
                provider,
                model,
                usage,
                ..
            } => Some(CacheEntry::Usage {
                kind: kind.unwrap_or_default().to_owned(),
                provider: provider.clone(),
                model: model.clone(),
                timestamp_ms,
                usage: Box::new(usage.clone()),
            }),
            _ => None,
        }
    }

    /// The assistant message this entry is, `entry.type === "message" && role === "assistant"`.
    fn assistant(&self) -> Option<&AssistantMessage> {
        let CacheEntry::Message { message } = self else {
            return None;
        };
        let dpi_agent::AgentMessage::Llm(dpi_ai_core::Message::Assistant(assistant)) = &**message
        else {
            return None;
        };
        Some(assistant)
    }

    /// Whether the entry ends the current scan segment.
    fn resets(&self) -> bool {
        matches!(self, CacheEntry::Compaction | CacheEntry::BranchSummary)
    }
}

/// `usage.input + usage.cacheRead + usage.cacheWrite`, the prompt this turn was billed for.
fn prompt_tokens(usage: &Usage) -> f64 {
    usage.input.get() + usage.cache_read.get() + usage.cache_write.get()
}

/// `${message.provider}/${message.model}`, the identity a model change compares by.
fn model_key(provider: &str, model: &str) -> String {
    format!("{provider}/{model}")
}

/// `detectMiss`: one message's miss relative to the previous request.
///
/// The three returns of `undefined` are the whole rule: there is no previous request, the prompt is
/// empty, or the turn reported no cache activity and none was seen before it.
#[must_use]
pub fn detect_miss(
    previous: Option<&CacheEntryPrevious>,
    message: &AssistantMessage,
    models: &dyn ModelPriceSource,
) -> Option<CacheMiss> {
    let previous = previous?;
    let usage = &message.usage;
    let tokens = prompt_tokens(usage);
    if tokens <= 0.0 {
        return None;
    }
    let reported = usage.cache_read.get() + usage.cache_write.get();
    if reported == 0.0 && !previous.reported_cache {
        return None;
    }
    let missed_tokens = previous.prompt_tokens.min(tokens) - usage.cache_read.get();
    if missed_tokens <= NOISE_FLOOR_TOKENS {
        return None;
    }
    // The paid rate comes from this message's own breakdown: missed tokens can only be in the input
    // or cache-write bucket, so their cost is already known exactly.
    let paid_tokens = usage.input.get() + usage.cache_write.get();
    let paid_per_token = if paid_tokens > 0.0 {
        (usage.cost.input.get() + usage.cost.cache_write.get()) / paid_tokens
    } else {
        0.0
    };
    let read_per_token = if usage.cache_read.get() > 0.0 {
        usage.cost.cache_read.get() / usage.cache_read.get()
    } else {
        models
            .cache_read_price(message.provider.as_str(), &message.model)
            .unwrap_or(0.0)
            / 1_000_000.0
    };
    Some(CacheMiss {
        missed_tokens,
        missed_cost: missed_tokens * (paid_per_token - read_per_token).max(0.0),
        idle_ms: (message.timestamp.get() - previous.timestamp).max(0.0),
        model_changed: model_key(message.provider.as_str(), &message.model) != previous.model_key,
    })
}

/// `PreviousRequest`, as a caller can name it.
///
/// The scan's own type is private because `CacheMiss` is the only thing a caller reads; this alias
/// exists so [`detect_miss`] can be called with a request a caller recorded, which is what a
/// "would this message have counted?" diagnostic needs.
pub type CacheEntryPrevious = PreviousRequest;

/// A previous request a caller can build, `asPreviousRequest`.
///
/// `reported_cache` is the sticky flag the caller carries from its own scan; `None` when the message's
/// prompt is empty, which is what makes the next turn's miss uncountable.
#[must_use]
pub fn as_previous_request(
    message: &AssistantMessage,
    reported_cache: bool,
) -> Option<CacheEntryPrevious> {
    let usage = &message.usage;
    let tokens = prompt_tokens(usage);
    if tokens <= 0.0 {
        return None;
    }
    Some(PreviousRequest {
        prompt_tokens: tokens,
        model_key: model_key(message.provider.as_str(), &message.model),
        timestamp: message.timestamp.get(),
        reported_cache: reported_cache || usage.cache_read.get() + usage.cache_write.get() > 0.0,
    })
}

/// One scan's answer: the last request seen, the totals, and the misses in entry order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CacheScan {
    /// The last request the scan saw, which a later `detect_cache_miss` continues from.
    pub previous: Option<CacheEntryPrevious>,
    /// The cumulative totals.
    pub totals: CacheWasteTotals,
    /// The counted misses, by entry index, in the order they were found.
    pub misses: BTreeMap<usize, CacheMiss>,
}

/// `scan`: one pass over the branch.
///
/// A warmer's usage entry becomes the previous request with `reported_cache: true`, because a warmer's
/// whole purpose is to keep an entry alive: a miss right after one is a real miss.
#[must_use]
pub fn scan(entries: &[CacheEntry], models: &dyn ModelPriceSource) -> CacheScan {
    let mut previous: Option<PreviousRequest> = None;
    let mut totals = CacheWasteTotals::default();
    let mut misses = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if entry.resets() {
            previous = None;
            continue;
        }
        if let CacheEntry::Usage {
            kind,
            provider,
            model,
            timestamp_ms,
            usage,
        } = entry
            && kind == CACHE_WARM_ENTRY_KIND
        {
            let tokens = prompt_tokens(usage);
            if tokens > 0.0 {
                previous = Some(PreviousRequest {
                    prompt_tokens: tokens,
                    model_key: model_key(provider, model),
                    timestamp: *timestamp_ms,
                    reported_cache: true,
                });
            }
            continue;
        }
        let Some(message) = entry.assistant() else {
            continue;
        };
        if let Some(miss) = detect_miss(previous.as_ref(), message, models) {
            totals.missed_tokens += miss.missed_tokens;
            totals.missed_cost += miss.missed_cost;
            totals.miss_count += 1;
            misses.insert(index, miss);
        }
        let reported = previous
            .as_ref()
            .is_some_and(|previous| previous.reported_cache);
        previous = as_previous_request(message, reported).or(previous);
    }
    CacheScan {
        previous,
        totals,
        misses,
    }
}

/// `computeCacheWaste`: the cumulative totals across a branch.
#[must_use]
pub fn compute_cache_waste(
    entries: &[CacheEntry],
    models: &dyn ModelPriceSource,
) -> CacheWasteTotals {
    scan(entries, models).totals
}

/// `collectCacheMisses`: every counted miss, keyed by the entry that paid for it.
#[must_use]
pub fn collect_cache_misses(
    entries: &[CacheEntry],
    models: &dyn ModelPriceSource,
) -> BTreeMap<usize, CacheMiss> {
    scan(entries, models).misses
}

/// `detectCacheMiss`: whether a just-completed message would count.
///
/// `entries` must not yet contain `message`: in the original `message_end` fires before persistence,
/// which is why this takes the branch as it stands and the message separately.
#[must_use]
pub fn detect_cache_miss(
    entries: &[CacheEntry],
    message: &AssistantMessage,
    models: &dyn ModelPriceSource,
) -> Option<CacheMiss> {
    let previous = scan(entries, models).previous;
    detect_miss(previous.as_ref(), message, models)
}

/// Whether a message's prompt should have been cached, for a transcript notice: the idle gap is over
/// the TTL *or* the model changed.
///
/// The original mentions the TTL as "the likely cause"; this is the predicate it renders for, stated
/// once so a renderer does not restate it.
#[must_use]
pub fn miss_is_actionable(miss: &CacheMiss) -> bool {
    miss.model_changed || miss.idle_ms > CACHE_TTL_MS
}

/// A message's prompt tokens, as the idle warning reports them.
#[must_use]
pub fn message_prompt_tokens(message: &AssistantMessage) -> f64 {
    prompt_tokens(&message.usage)
}

/// A zero usage block, for a test that needs a message with no tokens.
#[must_use]
pub fn empty_usage() -> Usage {
    Usage {
        input: JsNumber::new(0.0),
        output: JsNumber::new(0.0),
        cache_read: JsNumber::new(0.0),
        cache_write: JsNumber::new(0.0),
        cache_write1h: None,
        reasoning: None,
        total_tokens: JsNumber::new(0.0),
        cost: dpi_ai_core::UsageCost::default(),
        extra: dpi_ai_core::Extra::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::UsageCost;

    fn usage(input: f64, cache_read: f64, cache_write: f64) -> Usage {
        Usage {
            input: JsNumber::new(input),
            output: JsNumber::new(0.0),
            cache_read: JsNumber::new(cache_read),
            cache_write: JsNumber::new(cache_write),
            cache_write1h: None,
            reasoning: None,
            total_tokens: JsNumber::new(input + cache_read + cache_write),
            cost: UsageCost {
                input: JsNumber::new(input / 1_000_000.0),
                output: JsNumber::new(0.0),
                cache_read: JsNumber::new(cache_read / 10_000_000.0),
                cache_write: JsNumber::new(cache_write / 1_000_000.0),
                total: JsNumber::new(0.0),
                total_from_provider: None,
                extra: dpi_ai_core::Extra::new(),
            },
            extra: dpi_ai_core::Extra::new(),
        }
    }

    fn message(provider: &str, model: &str, usage: Usage, timestamp: f64) -> AssistantMessage {
        AssistantMessage {
            role: dpi_ai_core::message::AssistantRole::Assistant,
            content: Vec::new(),
            api: dpi_ai_core::Api::from("anthropic-messages"),
            provider: dpi_ai_core::ProviderId::from(provider),
            model: model.to_owned(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage,
            stop_reason: dpi_ai_core::StopReason::Stop,
            deferred: None,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: JsNumber::new(timestamp),
            duration_ms: None,
            extra: dpi_ai_core::Extra::new(),
        }
    }

    fn entry(message: AssistantMessage) -> CacheEntry {
        CacheEntry::Message {
            message: Box::new(dpi_agent::AgentMessage::assistant(message)),
        }
    }

    fn no_prices(_provider: &str, _model: &str) -> Option<f64> {
        None
    }

    #[test]
    fn the_first_turn_is_never_a_miss() {
        let entries = vec![entry(message("p", "m", usage(2000.0, 0.0, 0.0), 0.0))];
        assert_eq!(compute_cache_waste(&entries, &no_prices).miss_count, 0);
    }

    #[test]
    fn a_turn_below_the_noise_floor_is_not_counted() {
        let entries = vec![
            // 5000 in the first prompt, all of it read from cache, so the second turn is comparable.
            entry(message("p", "m", usage(1000.0, 4000.0, 0.0), 0.0)),
            // 5000 in the previous prompt, 4900 read: 100 missed, under the 1024 floor.
            entry(message("p", "m", usage(100.0, 4900.0, 0.0), 1.0)),
        ];
        assert_eq!(compute_cache_waste(&entries, &no_prices).miss_count, 0);
    }

    #[test]
    fn a_large_miss_on_a_cache_reading_provider_is_counted() {
        let entries = vec![
            entry(message("p", "m", usage(1000.0, 4000.0, 0.0), 0.0)),
            // 5000 in the previous prompt, 1000 read: 4000 missed.
            entry(message("p", "m", usage(5000.0, 1000.0, 0.0), 60_000.0)),
        ];
        let totals = compute_cache_waste(&entries, &no_prices);
        assert_eq!(totals.miss_count, 1);
        assert_eq!(totals.missed_tokens, 4000.0);
        assert!(totals.missed_cost > 0.0);
    }

    #[test]
    fn a_provider_that_never_reports_caching_is_not_counted() {
        let entries = vec![
            entry(message("p", "m", usage(3000.0, 0.0, 0.0), 0.0)),
            entry(message("p", "m", usage(3000.0, 0.0, 0.0), 1.0)),
        ];
        assert_eq!(compute_cache_waste(&entries, &no_prices).miss_count, 0);
    }

    #[test]
    fn a_total_miss_after_cache_activity_is_counted() {
        let entries = vec![
            entry(message("p", "m", usage(1000.0, 10_000.0, 0.0), 0.0)),
            entry(message("p", "m", usage(9000.0, 0.0, 0.0), 1.0)),
        ];
        let totals = compute_cache_waste(&entries, &no_prices);
        assert_eq!(totals.miss_count, 1);
        assert_eq!(totals.missed_tokens, 9_000.0);
    }

    #[test]
    fn a_compaction_resets_the_scan() {
        let entries = vec![
            entry(message("p", "m", usage(1000.0, 10_000.0, 0.0), 0.0)),
            CacheEntry::Compaction,
            entry(message("p", "m", usage(9000.0, 0.0, 0.0), 1.0)),
        ];
        assert_eq!(compute_cache_waste(&entries, &no_prices).miss_count, 0);
    }

    #[test]
    fn a_model_switch_is_counted_and_flagged() {
        let entries = vec![
            entry(message("p", "one", usage(1000.0, 10_000.0, 0.0), 0.0)),
            entry(message("p", "two", usage(9000.0, 0.0, 0.0), 1.0)),
        ];
        let misses = collect_cache_misses(&entries, &no_prices);
        let (_, miss) = misses.iter().next().expect("one counted miss");
        assert!(miss.model_changed);
    }

    #[test]
    fn a_warmer_entry_seeds_the_previous_request() {
        let entries = vec![
            CacheEntry::Usage {
                kind: CACHE_WARM_ENTRY_KIND.to_owned(),
                provider: "p".to_owned(),
                model: "m".to_owned(),
                timestamp_ms: 0.0,
                usage: Box::new(usage(1000.0, 10_000.0, 0.0)),
            },
            entry(message("p", "m", usage(9000.0, 0.0, 0.0), 1.0)),
        ];
        let totals = compute_cache_waste(&entries, &no_prices);
        assert_eq!(totals.miss_count, 1, "a warmer makes the next miss real");
    }

    #[test]
    fn an_ordinary_usage_entry_is_not_a_previous_request() {
        let entries = vec![
            CacheEntry::Usage {
                kind: "other".to_owned(),
                provider: "p".to_owned(),
                model: "m".to_owned(),
                timestamp_ms: 0.0,
                usage: Box::new(usage(1000.0, 10_000.0, 0.0)),
            },
            entry(message("p", "m", usage(9000.0, 0.0, 0.0), 1.0)),
        ];
        assert_eq!(compute_cache_waste(&entries, &no_prices).miss_count, 0);
    }
}
