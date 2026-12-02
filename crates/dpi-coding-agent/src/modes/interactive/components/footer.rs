// The footer: the working directory, token totals, cost, context usage, and the model on the right.
//
// `footer.ts` is 302 lines and four ideas:
//
//   1. **The stats scan is cached.** Summing every entry and reading the context usage happens on every
//      frame otherwise. The cache key is the session, the leaf, the entry count, and the model whose
//      window applies - because entries are append-only and every append moves the leaf, those four are
//      the only things that can change the answer.
//   2. **The cache-hit rate is the *latest* assistant turn's**, not an average. A session that just hit
//      the cache shows a high rate; one that missed shows a low one, which is the number a user can act
//      on. It is `None` when that turn had no prompt tokens, rather than `0`.
//   3. **The context percentage is coloured by severity** - over 90 is an error, over 70 a warning - and
//      each part is dimmed *separately*, because a dim wrapper around a coloured section would be reset
//      by the section's own reset.
//   4. **The right side is dropped before the left is squeezed.** The model name is truncated, then
//      dropped entirely, before the stats are allowed to lose precision.
//
// ## The session seam
//
// The original reads `AgentSession` directly. This module takes a [`FooterState`] instead: the footer is a
// renderer, and tying it to the session type would make it untestable without a live provider. The
// interactive mode builds the state from the session each frame.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;

use dpi_ai_core::model::{Model, ModelThinkingLevel};
use dpi_tui::component::Component;
use dpi_tui::transform::truncate_to_width;
use dpi_tui::width::visible_width;

use crate::core::agent_session::AgentSession;
use crate::core::agent_session::config::{ContextUsage, TokenTotals};
use crate::core::agent_session::seams::SessionEntry;
use crate::core::footer_data_provider::FooterDataProvider;
use crate::modes::interactive::theme::theme::Theme;
use crate::utils::paths::{
    PathInputOptions, host_path_platform, is_path_within, resolve_path, shorten_home_path,
};

/// The minimum gap between the stats and the model name.
const MIN_PADDING: usize = 2;

/// The percentage above which the context figure is an error.
const CONTEXT_ERROR_PERCENT: f64 = 90.0;
/// The percentage above which the context figure is a warning.
const CONTEXT_WARNING_PERCENT: f64 = 70.0;

/// A status line must be one line: newlines, tabs and runs of spaces are collapsed.
#[must_use]
pub fn sanitize_status_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_was_space = false;
    for character in text.chars() {
        let character = match character {
            '\r' | '\n' | '\t' => ' ',
            other => other,
        };
        if character == ' ' {
            if last_was_space {
                continue;
            }
            last_was_space = true;
        } else {
            last_was_space = false;
        }
        out.push(character);
    }
    out.trim().to_owned()
}

/// A token count as the footer shows it: `999`, `1.2k`, `12k`, `1.2M`, `12M`.
#[must_use]
pub fn format_tokens(count: f64) -> String {
    if count < 1000.0 {
        return format_count(count);
    }
    if count < 10_000.0 {
        return format!("{:.1}k", count / 1000.0);
    }
    if count < 1_000_000.0 {
        return format!("{}k", (count / 1000.0).round());
    }
    if count < 10_000_000.0 {
        return format!("{:.1}M", count / 1_000_000.0);
    }
    format!("{}M", (count / 1_000_000.0).round())
}

/// A number as JavaScript's `toString` writes it: no trailing `.0` on an integer.
fn format_count(count: f64) -> String {
    if count.fract() == 0.0 && count.is_finite() {
        format!("{}", count as i64)
    } else {
        format!("{count}")
    }
}

/// The working directory with the home directory collapsed to `~`.
///
/// A directory outside the home directory is shown as written, because `~` would be a lie about a path
/// the user can reach from anywhere.
#[must_use]
pub fn format_cwd_for_footer(cwd: &str, home: Option<&str>) -> String {
    let Some(home) = home.filter(|home| !home.is_empty()) else {
        return cwd.to_owned();
    };
    let options = PathInputOptions::default();
    let platform = host_path_platform();
    let resolved_cwd = resolve_path(cwd, ".", &options);
    let resolved_home = resolve_path(home, ".", &options);
    // Outside the home directory the path is returned exactly as it was given, not resolved: `~` would
    // be a lie about a path the user can reach from anywhere.
    if !is_path_within(&resolved_home, &resolved_cwd, platform) {
        return cwd.to_owned();
    }
    // The same replacement `shortenHomePath` performs, which is what the original calls.
    shorten_home_path(&resolved_cwd, &resolved_home, platform)
}

/// The model thinking level as the footer spells it.
#[must_use]
pub fn thinking_level_label(level: ModelThinkingLevel) -> &'static str {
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

/// Everything the footer reads, gathered by the interactive mode once per frame.
#[derive(Clone, Debug)]
pub struct FooterState {
    /// The session's id, part of the stats cache key.
    pub session_id: String,
    /// The current leaf, which moves on every append.
    pub leaf_id: Option<String>,
    /// The working directory.
    pub cwd: String,
    /// The home directory, for the `~` shorthand.
    pub home: Option<String>,
    /// The session's name, when the user set one.
    pub session_name: Option<String>,
    /// The session's entries, in order.
    pub entries: Vec<SessionEntry>,
    /// The model in use.
    pub model: Option<Model>,
    /// The thinking level in use.
    pub thinking_level: ModelThinkingLevel,
    /// The model that answered the latest request, when routing is on.
    pub routed_model: Option<(Model, Option<ModelThinkingLevel>)>,
    /// How much context the conversation occupies.
    pub context_usage: Option<ContextUsage>,
    /// How many providers are configured, which decides whether the provider is named.
    pub available_provider_count: usize,
    /// The git branch, when the directory is a repository.
    pub git_branch: Option<String>,
    /// Extension status lines, keyed by extension.
    pub extension_statuses: Vec<(String, String)>,
    /// Whether the current model's provider is subscription-backed.
    pub using_subscription: bool,
    /// Whether experimental features are on.
    pub experimental: bool,
}

/// What the stats scan produces, and what the cache holds.
#[derive(Clone, Debug, PartialEq)]
struct SessionStats {
    session_id: String,
    leaf_id: Option<String>,
    entry_count: usize,
    limits_model_id: Option<String>,
    totals: TokenTotals,
    latest_cache_hit_rate: Option<f64>,
    context_usage: Option<ContextUsage>,
}

/// The footer line pair, plus extension statuses when there are any.
pub struct Footer {
    theme: Arc<Theme>,
    /// Whether auto-compaction is on, which the context figure annotates.
    auto_compact_enabled: bool,
    stats: RefCell<Option<SessionStats>>,
}

/// The footer mounted by interactive mode, refreshed when the session changes.
pub struct SessionFooter {
    session: AgentSession,
    provider: Arc<FooterDataProvider>,
    footer: Footer,
    state: FooterState,
}

impl SessionFooter {
    /// Creates a footer from the current session and its shared footer data.
    #[must_use]
    pub fn new(
        session: AgentSession,
        provider: Arc<FooterDataProvider>,
        theme: &'static Theme,
    ) -> Self {
        Self::with_theme(session, provider, Arc::new(theme.clone()))
    }

    /// Creates a footer using a shared theme.
    pub fn with_theme(
        session: AgentSession,
        provider: Arc<FooterDataProvider>,
        theme: Arc<Theme>,
    ) -> Self {
        let state = Self::snapshot(&session, &provider);
        let mut footer = Footer::with_theme(theme);
        footer.set_auto_compact_enabled(session.settings().compaction_enabled());
        Self {
            session,
            provider,
            footer,
            state,
        }
    }

    /// Updates the snapshot after session or footer data changes.
    pub fn refresh(&mut self) {
        self.state = Self::snapshot(&self.session, &self.provider);
        self.footer
            .set_auto_compact_enabled(self.session.settings().compaction_enabled());
    }

    /// Applies a newly selected theme.
    pub fn set_theme(&mut self, theme: Arc<Theme>) {
        self.footer.theme = theme;
    }

    fn snapshot(session: &AgentSession, provider: &FooterDataProvider) -> FooterState {
        let models = &session.dependencies().models;
        let model = session.model();
        let available_provider_count = models
            .available_models()
            .into_iter()
            .map(|model| model.provider.to_string())
            .collect::<HashSet<_>>()
            .len();
        // `isUsingSubscription`: OAuth, with the provider declaring the flow a subscription. Kimi
        // Coding is the exception the original spells out - an API key that is nonetheless
        // subscription-backed.
        let using_subscription = model.as_ref().is_some_and(|model| {
            model.provider.as_str() == "kimi-coding"
                || models.is_using_subscription(model.provider.as_str())
        });
        FooterState {
            session_id: session.session_id(),
            leaf_id: session.store().leaf_id(),
            cwd: session.store().cwd(),
            home: std::env::var("HOME")
                .ok()
                .or_else(|| std::env::var("USERPROFILE").ok()),
            session_name: session.session_name(),
            entries: session.store().entries(),
            model,
            thinking_level: session.thinking_level(),
            routed_model: session.routed_model(),
            context_usage: session.context_usage(),
            available_provider_count,
            git_branch: provider.get_git_branch(),
            extension_statuses: provider.get_extension_statuses(),
            using_subscription,
            experimental: false,
        }
    }
}

impl Component for SessionFooter {
    fn render(&self, width: usize) -> Vec<String> {
        self.footer.render_footer(&self.state, width)
    }

    fn invalidate(&mut self) {
        self.footer.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

impl Footer {
    /// A footer with auto-compaction assumed on, which is the original's default.
    #[must_use]
    pub fn new(theme: &'static Theme) -> Self {
        Self::with_theme(Arc::new(theme.clone()))
    }

    /// A footer using a shared theme.
    pub fn with_theme(theme: Arc<Theme>) -> Self {
        Self {
            theme,
            auto_compact_enabled: true,
            stats: RefCell::new(None),
        }
    }

    /// Sets whether the context figure is annotated `(auto)`.
    pub fn set_auto_compact_enabled(&mut self, enabled: bool) {
        self.auto_compact_enabled = enabled;
    }

    /// Scans the session's entries, reusing the previous scan when nothing that affects it changed.
    fn session_stats<'a>(&'a self, state: &FooterState) -> std::cell::RefMut<'a, SessionStats> {
        let entry_count = state.entries.len();
        let limits_model_id = state
            .routed_model
            .as_ref()
            .map(|(model, _)| model.id.clone())
            .or_else(|| state.model.as_ref().map(|model| model.id.clone()));
        let mut cache = self.stats.borrow_mut();
        let is_current = cache.as_ref().is_some_and(|cached| {
            cached.session_id == state.session_id
                && cached.leaf_id == state.leaf_id
                && cached.entry_count == entry_count
                && cached.limits_model_id == limits_model_id
        });
        if !is_current {
            let (totals, latest_cache_hit_rate) = scan_usage(&state.entries);
            *cache = Some(SessionStats {
                session_id: state.session_id.clone(),
                leaf_id: state.leaf_id.clone(),
                entry_count,
                limits_model_id,
                totals,
                latest_cache_hit_rate,
                context_usage: state.context_usage,
            });
        }
        std::cell::RefMut::map(cache, |cached| {
            cached.as_mut().expect("the stats were just filled")
        })
    }

    /// The two or three lines the footer draws.
    #[must_use]
    pub fn render_footer(&self, state: &FooterState, width: usize) -> Vec<String> {
        let theme = &self.theme;
        // The stats are read out of the cache before the rest so the borrow ends with the copies.
        let (totals, latest_cache_hit_rate, context_usage) = {
            let stats = self.session_stats(state);
            (
                stats.totals,
                stats.latest_cache_hit_rate,
                stats.context_usage,
            )
        };

        let context_window = context_usage
            .as_ref()
            .map(|usage| usage.context_window)
            .or_else(|| state.model.as_ref().map(|model| model.context_window.get()))
            .unwrap_or(0.0);

        // `contextUsage?.percent ?? 0` gives 0 when there is no context usage at all, and the `!== null`
        // check only turns `?` on an explicitly absent percentage on a *present* usage figure. That
        // distinction is the original's, and it is why `?` and `0.0%` mean different things.
        let context_usage_present = context_usage.is_some();
        let context_percent_value = context_usage
            .as_ref()
            .and_then(|usage| usage.percent)
            .unwrap_or(0.0);
        let context_percent = match context_usage.as_ref() {
            Some(usage) if usage.percent.is_none() => "?".to_owned(),
            _ if !context_usage_present => "0.0".to_owned(),
            // `toFixed(1)`: JavaScript prints `-0` as `0.0`, and a context figure that has not moved
            // is the one place a negative zero reaches the footer.
            _ => dpi_mcp::js_number::to_fixed(context_percent_value, 1),
        };

        let mut pwd = format_cwd_for_footer(&state.cwd, state.home.as_deref());
        if let Some(branch) = state
            .git_branch
            .as_ref()
            .filter(|branch| !branch.is_empty())
        {
            pwd = format!("{pwd} ({branch})");
        }
        if let Some(name) = state.session_name.as_ref().filter(|name| !name.is_empty()) {
            pwd = format!("{pwd} • {name}");
        }

        let mut stats_parts: Vec<String> = Vec::new();
        if totals.input > 0.0 {
            stats_parts.push(format!("↑{}", format_tokens(totals.input)));
        }
        if totals.output > 0.0 {
            stats_parts.push(format!("↓{}", format_tokens(totals.output)));
        }
        if totals.cache_read > 0.0 {
            stats_parts.push(format!("R{}", format_tokens(totals.cache_read)));
        }
        if totals.cache_write > 0.0 {
            stats_parts.push(format!("W{}", format_tokens(totals.cache_write)));
        }
        // The hit rate is only meaningful once something was cached, which is why it is gated on the
        // cache counters rather than shown whenever it is known.
        if totals.cache_read > 0.0 || totals.cache_write > 0.0 {
            if let Some(rate) = latest_cache_hit_rate {
                stats_parts.push(format!("CH{}%", dpi_mcp::js_number::to_fixed(rate, 1)));
            }
        }
        if totals.cost > 0.0 || state.using_subscription {
            let suffix = if state.using_subscription {
                " (sub)"
            } else {
                ""
            };
            stats_parts.push(format!(
                "${}{suffix}",
                dpi_mcp::js_number::to_fixed(totals.cost, 3)
            ));
        }

        let auto_indicator = if self.auto_compact_enabled {
            " (auto)"
        } else {
            ""
        };
        let window = format_tokens(context_window);
        let context_display = if context_percent == "?" {
            format!("?/{window}{auto_indicator}")
        } else {
            format!("{context_percent}%/{window}{auto_indicator}")
        };
        let context_str = if context_percent_value > CONTEXT_ERROR_PERCENT {
            theme.fg("error", &context_display)
        } else if context_percent_value > CONTEXT_WARNING_PERCENT {
            theme.fg("warning", &context_display)
        } else {
            context_display
        };
        stats_parts.push(context_str);
        if state.experimental {
            stats_parts.push(format!(
                "{} {}",
                theme.fg("dim", "•"),
                theme.bold(&theme.fg("warning", "xp"))
            ));
        }

        let mut stats_left = stats_parts.join(" ");
        let mut stats_left_width = visible_width(&stats_left);
        // The left side is only truncated once it cannot fit at all; the right side gives way first.
        if stats_left_width > width {
            stats_left = truncate_to_width(&stats_left, width, "...", false);
            stats_left_width = visible_width(&stats_left);
        }

        let model_name = state
            .model
            .as_ref()
            .map(|model| model.id.clone())
            .unwrap_or_else(|| "no-model".to_owned());
        let mut right_side = model_name.clone();
        if state.model.as_ref().is_some_and(|model| model.reasoning) {
            let level = thinking_level_label(state.thinking_level);
            right_side = if state.thinking_level == ModelThinkingLevel::Off {
                format!("{model_name} • thinking off")
            } else {
                format!("{model_name} • {level}")
            };
        }
        // A virtual model routes each request, so the footer names where the last one went.
        if let Some((routed, level)) = state.routed_model.as_ref() {
            let suffix = level
                .map(|level| format!(" • {}", thinking_level_label(level)))
                .unwrap_or_default();
            right_side = format!("{right_side} → {}{suffix}", routed.id);
        }

        // The provider is named only when a choice exists, and only if it fits.
        if state.available_provider_count > 1 {
            if let Some(model) = state.model.as_ref() {
                let with_provider = format!("({}) {right_side}", model.provider.as_str());
                if stats_left_width + MIN_PADDING + visible_width(&with_provider) <= width {
                    right_side = with_provider;
                }
            }
        }

        let right_width = visible_width(&right_side);
        let total_needed = stats_left_width + MIN_PADDING + right_width;
        let stats_line = if total_needed <= width {
            let padding = " ".repeat(width - stats_left_width - right_width);
            format!("{stats_left}{padding}{right_side}")
        } else {
            let available_for_right = width.saturating_sub(stats_left_width + MIN_PADDING);
            if available_for_right > 0 {
                let truncated = truncate_to_width(&right_side, available_for_right, "", false);
                let truncated_width = visible_width(&truncated);
                let padding = " ".repeat(width.saturating_sub(stats_left_width + truncated_width));
                format!("{stats_left}{padding}{truncated}")
            } else {
                stats_left.clone()
            }
        };

        // The coloured context figure ends with a reset, which would clear an outer dim wrapper, so the
        // two halves are dimmed separately.
        let remainder = &stats_line[stats_left.len().min(stats_line.len())..];
        let stats_line = format!(
            "{}{}",
            theme.fg("dim", &stats_left),
            theme.fg("dim", remainder)
        );

        let pwd_line = truncate_to_width(
            &theme.fg("dim", &pwd),
            width,
            &theme.fg("dim", "..."),
            false,
        );
        let mut lines = vec![pwd_line, stats_line];

        if !state.extension_statuses.is_empty() {
            let mut statuses = state.extension_statuses.clone();
            statuses.sort_by(|a, b| a.0.cmp(&b.0));
            let joined = statuses
                .iter()
                .map(|(_, text)| sanitize_status_text(text))
                .collect::<Vec<_>>()
                .join(" ");
            lines.push(truncate_to_width(
                &joined,
                width,
                &theme.fg("dim", "..."),
                false,
            ));
        }
        lines
    }
}

impl Component for Footer {
    fn render(&self, width: usize) -> Vec<String> {
        // A footer needs its state to draw; with none it draws nothing rather than a misleading blank
        // line. The interactive mode always supplies one through `render_footer`.
        let _ = width;
        Vec::new()
    }

    fn invalidate(&mut self) {
        // The stats cache is keyed on the state, so an invalidate only has to drop it.
        *self.stats.borrow_mut() = None;
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Sums usage across every entry and finds the latest assistant turn's cache-hit rate.
fn scan_usage(entries: &[SessionEntry]) -> (TokenTotals, Option<f64>) {
    let mut totals = TokenTotals::default();
    let mut latest_cache_hit_rate = None;
    for entry in entries {
        match entry {
            SessionEntry::Usage { usage, .. } => totals.add(usage),
            SessionEntry::Message { message, .. } => {
                let Some(dpi_ai_core::Message::Assistant(assistant)) = message.as_message() else {
                    if let Some(dpi_ai_core::Message::ToolResult(result)) = message.as_message() {
                        if let Some(usage) = result.usage.as_ref() {
                            totals.add(usage);
                        }
                    }
                    continue;
                };
                totals.add(&assistant.usage);
                // Only an assistant turn moves the rate, and only when it had prompt tokens: a turn with
                // none says nothing about caching, which is why the rate becomes unknown rather than zero.
                let usage = &assistant.usage;
                let prompt_tokens =
                    usage.input.get() + usage.cache_read.get() + usage.cache_write.get();
                latest_cache_hit_rate = if prompt_tokens > 0.0 {
                    Some((usage.cache_read.get() / prompt_tokens) * 100.0)
                } else {
                    None
                };
            }
            SessionEntry::Compaction {
                usage: Some(usage), ..
            }
            | SessionEntry::BranchSummary {
                usage: Some(usage), ..
            } => totals.add(usage),
            _ => {}
        }
    }
    (totals, latest_cache_hit_rate)
}

/// A usage record for the tests, which only needs the numbers the footer reads.
#[cfg(test)]
fn usage(input: f64, output: f64, cache_read: f64, cost: f64) -> dpi_ai_core::Usage {
    use dpi_ai_core::JsNumber;
    dpi_ai_core::Usage {
        input: JsNumber::new(input),
        output: JsNumber::new(output),
        cache_read: JsNumber::new(cache_read),
        cache_write: JsNumber::new(0.0),
        cache_write1h: None,
        reasoning: None,
        total_tokens: JsNumber::new(input + output),
        cost: dpi_ai_core::usage::UsageCost {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;
    use dpi_ai_core::JsNumber;

    /// An assistant turn, which is the only entry kind that moves the cache-hit rate.
    fn assistant_entry(id: &str, input: f64, cache_read: f64) -> SessionEntry {
        let mut message = dpi_ai_core::AssistantMessage::pending(
            dpi_ai_core::Api::from("test"),
            dpi_ai_core::ProviderId::from("test"),
            "m",
            JsNumber::new(0.0),
        );
        message.usage = usage(input, 0.0, cache_read, 0.0);
        SessionEntry::Message {
            id: id.to_owned(),
            message: dpi_agent::AgentMessage::assistant(message),
        }
    }

    fn state() -> FooterState {
        FooterState {
            session_id: "s".into(),
            leaf_id: Some("l".into()),
            cwd: "/work".into(),
            home: None,
            session_name: None,
            entries: Vec::new(),
            model: None,
            thinking_level: ModelThinkingLevel::Off,
            routed_model: None,
            context_usage: None,
            available_provider_count: 1,
            git_branch: None,
            extension_statuses: Vec::new(),
            using_subscription: false,
            experimental: false,
        }
    }

    #[test]
    fn token_counts_switch_format_at_each_magnitude() {
        assert_eq!(format_tokens(999.0), "999");
        assert_eq!(format_tokens(1200.0), "1.2k");
        assert_eq!(format_tokens(12_000.0), "12k");
        assert_eq!(format_tokens(1_200_000.0), "1.2M");
        assert_eq!(format_tokens(12_000_000.0), "12M");
    }

    #[test]
    fn a_status_line_collapses_whitespace_to_one_line() {
        assert_eq!(sanitize_status_text("a\nb\tc\r\nd"), "a b c d");
        assert_eq!(sanitize_status_text("  many   spaces  "), "many spaces");
    }

    #[test]
    fn a_directory_inside_home_is_shown_with_a_tilde() {
        let home = "/home/user";
        assert_eq!(
            format_cwd_for_footer("/home/user/project", Some(home)),
            "~/project"
        );
        assert_eq!(format_cwd_for_footer("/home/user", Some(home)), "~");
    }

    #[test]
    fn a_directory_outside_home_is_shown_as_written() {
        assert_eq!(
            format_cwd_for_footer("/srv/app", Some("/home/user")),
            "/srv/app"
        );
        // A sibling that merely starts with the home name is not inside it.
        assert_eq!(
            format_cwd_for_footer("/home/user2/app", Some("/home/user")),
            "/home/user2/app"
        );
    }

    #[test]
    fn no_home_leaves_the_directory_alone() {
        assert_eq!(format_cwd_for_footer("/srv/app", None), "/srv/app");
        assert_eq!(format_cwd_for_footer("/srv/app", Some("")), "/srv/app");
    }

    #[test]
    fn the_footer_draws_a_directory_line_and_a_stats_line() {
        let footer = Footer::new(default_theme());
        let lines = footer.render_footer(&state(), 60);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("/work"), "got {:?}", lines[0]);
        // With no context usage the percentage reads 0.0, not `?`.
        assert!(lines[1].contains("0.0%"), "got {:?}", lines[1]);
    }

    #[test]
    fn an_unknown_percentage_shows_a_question_mark() {
        let footer = Footer::new(default_theme());
        let mut state = state();
        state.context_usage = Some(ContextUsage {
            tokens: None,
            context_window: 200_000.0,
            percent: None,
        });
        let lines = footer.render_footer(&state, 60);
        assert!(lines[1].contains("?/200k"), "got {:?}", lines[1]);
    }

    #[test]
    fn usage_appears_only_for_counters_that_are_non_zero() {
        let footer = Footer::new(default_theme());
        let mut state = state();
        state.entries = vec![SessionEntry::Usage {
            id: "u".into(),
            provider: "p".into(),
            model: "m".into(),
            usage: usage(1500.0, 0.0, 0.0, 0.0),
        }];
        let lines = footer.render_footer(&state, 80);
        assert!(lines[1].contains("↑1.5k"), "got {:?}", lines[1]);
        assert!(!lines[1].contains('↓'), "an unused direction is omitted");
    }

    #[test]
    fn the_cache_hit_rate_is_the_latest_turn_not_an_average() {
        let footer = Footer::new(default_theme());
        let mut state = state();
        // A 50% hit followed by a full miss: the rate is the last turn's, which is 0, not the 25%
        // average of the two.
        state.entries = vec![
            assistant_entry("a1", 100.0, 100.0),
            assistant_entry("a2", 200.0, 0.0),
        ];
        let lines = footer.render_footer(&state, 80);
        assert!(lines[1].contains("CH0.0%"), "got {:?}", lines[1]);
    }

    #[test]
    fn the_cache_hit_rate_is_hidden_when_nothing_was_cached() {
        let footer = Footer::new(default_theme());
        let mut state = state();
        state.entries = vec![assistant_entry("a1", 100.0, 0.0)];
        let lines = footer.render_footer(&state, 80);
        assert!(!lines[1].contains("CH"), "got {:?}", lines[1]);
    }

    #[test]
    fn a_usage_entry_does_not_move_the_cache_hit_rate() {
        // Only an assistant turn reports a rate; a recorded usage entry carries no cache figure.
        let footer = Footer::new(default_theme());
        let mut state = state();
        state.entries = vec![SessionEntry::Usage {
            id: "u".into(),
            provider: "p".into(),
            model: "m".into(),
            usage: usage(100.0, 0.0, 100.0, 0.0),
        }];
        let lines = footer.render_footer(&state, 80);
        assert!(!lines[1].contains("CH"), "got {:?}", lines[1]);
    }

    #[test]
    fn a_subscription_shows_a_marker_even_with_no_cost() {
        let footer = Footer::new(default_theme());
        let mut state = state();
        state.using_subscription = true;
        let lines = footer.render_footer(&state, 80);
        assert!(lines[1].contains("$0.000 (sub)"), "got {:?}", lines[1]);
    }

    #[test]
    fn the_context_figure_is_annotated_when_auto_compaction_is_on() {
        let mut footer = Footer::new(default_theme());
        footer.set_auto_compact_enabled(false);
        let lines = footer.render_footer(&state(), 80);
        assert!(!lines[1].contains("(auto)"), "got {:?}", lines[1]);
        footer.set_auto_compact_enabled(true);
        let lines = footer.render_footer(&state(), 80);
        assert!(lines[1].contains("(auto)"), "got {:?}", lines[1]);
    }

    #[test]
    fn a_narrow_footer_keeps_the_stats_and_drops_the_model_name() {
        let footer = Footer::new(default_theme());
        let mut state = state();
        state.model = Some(Model {
            id: "a-very-long-model-identifier".into(),
            ..Model::default()
        });
        let lines = footer.render_footer(&state, 20);
        // The model name gives way before the stats do.
        assert!(lines[1].contains("0.0%"), "got {:?}", lines[1]);
        assert!(visible_width(&lines[1]) <= 20, "got {:?}", lines[1]);
    }

    #[test]
    fn every_line_fits_the_width() {
        let footer = Footer::new(default_theme());
        let mut state = state();
        state.cwd = "/a/very/deep/path/that/goes/on/and/on/for/a/while".into();
        state.extension_statuses = vec![("x".into(), "a status that is quite long indeed".into())];
        for width in [10usize, 20, 40, 80] {
            for line in footer.render_footer(&state, width) {
                assert!(visible_width(&line) <= width, "{line:?} wider than {width}");
            }
        }
    }

    #[test]
    fn extension_statuses_get_their_own_line_sorted_by_key() {
        let footer = Footer::new(default_theme());
        let mut state = state();
        state.extension_statuses = vec![
            ("zeta".into(), "second".into()),
            ("alpha".into(), "first".into()),
        ];
        let lines = footer.render_footer(&state, 80);
        assert_eq!(lines.len(), 3);
        assert!(lines[2].contains("first second"), "got {:?}", lines[2]);
    }

    #[test]
    fn the_stats_are_cached_until_the_leaf_or_entry_count_moves() {
        let footer = Footer::new(default_theme());
        let mut state = state();
        state.entries = vec![SessionEntry::Usage {
            id: "u".into(),
            provider: "p".into(),
            model: "m".into(),
            usage: usage(1000.0, 0.0, 0.0, 0.0),
        }];
        let first = footer.render_footer(&state, 80);
        let second = footer.render_footer(&state, 80);
        assert_eq!(first, second);

        // A new leaf and a new entry force a rescan, which picks up the second record.
        state.leaf_id = Some("l2".into());
        state.entries.push(SessionEntry::Usage {
            id: "u2".into(),
            provider: "p".into(),
            model: "m".into(),
            usage: usage(1000.0, 0.0, 0.0, 0.0),
        });
        let third = footer.render_footer(&state, 80);
        assert!(third[1].contains("↑2.0k"), "got {:?}", third[1]);
    }
}
