// `/session`: the session's file, id, message counts, tokens and cost, `handleSessionCommand`.
//
// The text is a transcription of the original's `renderInfo`, minus the two sections that read state the
// port does not keep yet: the cache-warming block and the per-model cost breakdown. Their numbers come
// from `cacheWarmingStatus` and a usage-by-model aggregation over the entry list; neither has a ported
// source, and inventing zeros would read as real answers.

use crate::core::agent_session::AgentSession;

use super::context::{CommandSink, Dispatch, Frame};

/// Runs `/session`.
pub fn handle(session: &AgentSession, sink: &dyn CommandSink) -> Dispatch {
    sink.section("Session Info", &session_info(session), Frame::Plain);
    Dispatch::Done
}

/// The body of the `/session` block.
#[must_use]
pub fn session_info(session: &AgentSession) -> String {
    let stats = session.session_stats();
    let mut info = String::new();
    if let Some(name) = session.session_name() {
        info.push_str(&format!("Name: {name}\n"));
    }
    info.push_str(&format!(
        "File: {}\n",
        stats.session_file.as_deref().unwrap_or("In-memory")
    ));
    info.push_str(&format!("ID: {}\n\n", stats.session_id));

    info.push_str("Messages\n");
    info.push_str(&format!("Total: {}\n", stats.total_messages));
    info.push_str(&format!("User: {}\n", stats.user_messages));
    info.push_str(&format!("Assistant: {}\n", stats.assistant_messages));
    info.push_str(&format!(
        "Tools: {} calls, {} results\n\n",
        stats.tool_calls, stats.tool_results
    ));

    let tokens = stats.tokens;
    let prompt_tokens = tokens.input + tokens.cache_read + tokens.cache_write;
    info.push_str("Tokens\n");
    info.push_str(&format!("Input: {}\n", grouped(prompt_tokens)));
    info.push_str(&format!("Output: {}\n", grouped(tokens.output)));
    info.push_str(&format!("Total: {}\n", grouped(tokens.total())));

    // `Cache Warming`: the setting, the live status, and the two costs when the decision could
    // price them. The status formatter is `formatCacheWarmingStatus`, which needs "now" for the
    // armed-refresh phrasing.
    info.push_str("\nCache Warming\n");
    info.push_str(&format!(
        "Mode: {}\n",
        session.cache_warming_mode().as_str()
    ));
    let status = session.cache_warming_status();
    let status_text = status.as_ref().map_or_else(
        || "Inactive (cache warming unavailable)".to_owned(),
        |status| crate::core::cache_warmer::format_cache_warming_status(status, epoch_ms()),
    );
    info.push_str(&format!("Status: {status_text}\n"));
    if let Some(decision) = status
        .as_ref()
        .and_then(|status| status.decision.as_ref())
        .filter(|decision| decision.economics_available)
    {
        info.push_str(&format!("Cache miss penalty: ${:.3}\n", decision.miss_cost));
        info.push_str(&format!("Refresh cost: ${:.3}\n", decision.warm_cost));
    }
    // `getUsageCostBreakdown`: the bill per model, which the original lists when it says something the
    // total does not - more than one model, or one that is not the selected model.
    let breakdown = usage_breakdown(session);
    if stats.cost > 0.0 {
        info.push_str("\nCost\n");
        info.push_str(&format!("Total: ${:.3}", stats.cost));
        let selected = session
            .model()
            .map(|model| format!("{}/{}", model.provider.as_str(), model.id));
        let first_is_selected = breakdown
            .first()
            .is_some_and(|entry| Some(&entry.key) == selected.as_ref());
        if breakdown.len() > 1 || !first_is_selected {
            for entry in &breakdown {
                info.push_str(&format!(
                    "\n  {}: ${:.3} ({} tokens)",
                    entry.key,
                    entry.cost,
                    super::super::components::footer::format_tokens(entry.tokens)
                ));
            }
        }
    }

    info
}

/// One model's share of the bill, `UsageCostBreakdownEntry`.
struct CostLine {
    key: String,
    cost: f64,
    tokens: f64,
}

/// Aggregates usage per model over the whole session file, `getUsageCostBreakdown`.
///
/// Assistant messages are keyed by the model that *answered* (`responseModel`), a `usage` entry by the
/// model it names, and everything else that was billed - tool results, compactions, branch summaries -
/// under `Tools/summaries`, which is the original's bucket. Tokens are the four splits added up, not
/// `totalTokens`, because a provider that omits the total still reports the splits.
fn usage_breakdown(session: &AgentSession) -> Vec<CostLine> {
    use crate::core::agent_session::seams::SessionEntry;

    let mut order: Vec<String> = Vec::new();
    let mut totals: std::collections::HashMap<String, (f64, f64)> =
        std::collections::HashMap::new();
    let mut add = |order: &mut Vec<String>,
                   totals: &mut std::collections::HashMap<String, (f64, f64)>,
                   key: String,
                   usage: &pi_ai_core::Usage| {
        let slot = totals.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            (0.0, 0.0)
        });
        slot.0 += usage.cost.total.get();
        slot.1 += usage.input.get()
            + usage.output.get()
            + usage.cache_read.get()
            + usage.cache_write.get();
    };

    for entry in session.store().entries() {
        match &entry {
            SessionEntry::Message { message, .. } => match message.as_message() {
                Some(pi_ai_core::Message::Assistant(assistant)) => {
                    let model = assistant
                        .response_model
                        .clone()
                        .unwrap_or_else(|| assistant.model.clone());
                    add(
                        &mut order,
                        &mut totals,
                        format!("{}/{}", assistant.provider.as_str(), model),
                        &assistant.usage,
                    );
                }
                Some(pi_ai_core::Message::ToolResult(result)) => {
                    if let Some(usage) = &result.usage {
                        add(&mut order, &mut totals, "Tools/summaries".to_owned(), usage);
                    }
                }
                _ => {}
            },
            SessionEntry::Usage {
                provider,
                model,
                usage,
                ..
            } => add(
                &mut order,
                &mut totals,
                format!("{provider}/{model}"),
                usage,
            ),
            SessionEntry::Compaction {
                usage: Some(usage), ..
            }
            | SessionEntry::BranchSummary {
                usage: Some(usage), ..
            } => add(&mut order, &mut totals, "Tools/summaries".to_owned(), usage),
            _ => {}
        }
    }

    let mut lines: Vec<CostLine> = order
        .into_iter()
        .filter_map(|key| {
            let (cost, tokens) = totals.remove(&key)?;
            (cost > 0.0 || tokens > 0.0).then_some(CostLine { key, cost, tokens })
        })
        .collect();
    lines.sort_by(|a, b| b.cost.total_cmp(&a.cost));
    lines
}

/// The wall clock in epoch milliseconds, which `formatCacheWarmingStatus` compares against.
fn epoch_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_millis() as f64)
}

/// A token count with thousands separators, which is what `toLocaleString()` writes for an integer.
#[must_use]
pub fn grouped(value: f64) -> String {
    let rounded = value.round();
    let negative = rounded < 0.0;
    let digits = format!("{:.0}", rounded.abs());
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + usize::from(negative));
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    if negative { format!("-{out}") } else { out }
}

#[cfg(test)]
mod tests {
    use super::grouped;

    #[test]
    fn token_counts_carry_thousands_separators() {
        assert_eq!(grouped(0.0), "0");
        assert_eq!(grouped(999.0), "999");
        assert_eq!(grouped(1_000.0), "1,000");
        assert_eq!(grouped(1_234_567.0), "1,234,567");
        assert_eq!(grouped(12_345.6), "12,346");
        assert_eq!(grouped(-1_500.0), "-1,500");
    }
}
