// The runtime defaults shared by the settings accessors and the published settings schema.
//
// `core/settings-defaults.ts` is one `as const` object, read both by the accessors that fall back to
// it (`core/settings-manager.ts`) and by `core/settings-schema.ts` for the `default` annotation each
// property carries. A Rust binary has no module initialisation, so the object is a `static` pair of
// structs here; nothing mutates them.
//
// Only the string-valued defaults are untyped here. The original's `as const` keeps the literal types
// so the schema can pass them to TypeBox unchanged; a Rust enum per field would need a second
// mapping back to the text TypeBox writes, and the schema is where that text belongs.

/// `DEFAULT_MAX_AGENT_RETRY_DELAY_MS` from `@earendil-works/pi-ai/utils/retry`, imported by the
/// original as the value of `retry.maxAgentDelayMs`.
///
/// `dpi-ai`'s retry policy is not a dependency of this crate, and the constant is a plain number, so
/// it is restated here with the value the original carries.
pub const DEFAULT_MAX_AGENT_RETRY_DELAY_MS: i64 = 60_000;

/// `SETTINGS_DEFAULTS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingsDefaults {
    /// `transport`.
    pub transport: &'static str,
    /// `sessionShareDestination`.
    pub session_share_destination: &'static str,
    /// `steeringMode`.
    pub steering_mode: &'static str,
    /// `followUpMode`.
    pub follow_up_mode: &'static str,
    /// `compaction`.
    pub compaction: CompactionDefaults,
    /// `branchSummary`.
    pub branch_summary: BranchSummaryDefaults,
    /// `retry`.
    pub retry: RetryDefaults,
    /// `hideThinkingBlock`.
    pub hide_thinking_block: bool,
    /// `quietStartup`.
    pub quiet_startup: bool,
    /// `defaultProjectTrust`.
    pub default_project_trust: &'static str,
    /// `collapseChangelog`.
    pub collapse_changelog: bool,
    /// `enableAnalytics`.
    pub enable_analytics: bool,
    /// `enableSkillCommands`.
    pub enable_skill_commands: bool,
    /// `terminal`.
    pub terminal: TerminalDefaults,
    /// `images`.
    pub images: ImagesDefaults,
    /// `doubleEscapeAction`.
    pub double_escape_action: &'static str,
    /// `treeFilterMode`.
    pub tree_filter_mode: &'static str,
    /// `editorPaddingX`.
    pub editor_padding_x: i64,
    /// `outputPad`.
    pub output_pad: i64,
    /// `autocompleteMaxVisible`.
    pub autocomplete_max_visible: i64,
    /// `markdown`.
    pub markdown: MarkdownDefaults,
    /// `warnings`.
    pub warnings: WarningsDefaults,
    /// `notices`.
    pub notices: NoticesDefaults,
    /// `codemode`.
    pub codemode: CodemodeDefaults,
    /// `cacheWarming`.
    pub cache_warming: &'static str,
    /// `tuiMode`.
    pub tui_mode: &'static str,
    /// `fullscreenExitOutput`.
    pub fullscreen_exit_output: &'static str,
    /// `fullscreenScrollbar`.
    pub fullscreen_scrollbar: &'static str,
    /// `fullscreenCopyOnSelect`.
    pub fullscreen_copy_on_select: bool,
    /// `fullscreenWheelScrollLines`.
    pub fullscreen_wheel_scroll_lines: &'static str,
}

/// `SETTINGS_DEFAULTS.compaction`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionDefaults {
    /// `enabled`.
    pub enabled: bool,
    /// `reserveTokens`.
    pub reserve_tokens: i64,
    /// `keepRecentTokens`.
    pub keep_recent_tokens: i64,
}

/// `SETTINGS_DEFAULTS.branchSummary`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BranchSummaryDefaults {
    /// `reserveTokens`.
    pub reserve_tokens: i64,
    /// `skipPrompt`.
    pub skip_prompt: bool,
}

/// `SETTINGS_DEFAULTS.retry`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryDefaults {
    /// `enabled`.
    pub enabled: bool,
    /// `maxRetries`.
    pub max_retries: i64,
    /// `baseDelayMs`.
    pub base_delay_ms: i64,
    /// `maxAgentDelayMs`.
    pub max_agent_delay_ms: i64,
    /// `provider`.
    pub provider: ProviderRetryDefaults,
}

/// `SETTINGS_DEFAULTS.retry.provider`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderRetryDefaults {
    /// `maxRetryDelayMs`.
    pub max_retry_delay_ms: i64,
}

/// `SETTINGS_DEFAULTS.terminal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalDefaults {
    /// `showImages`.
    pub show_images: bool,
    /// `imageWidthCells`.
    pub image_width_cells: i64,
    /// `clearOnShrink`.
    pub clear_on_shrink: bool,
    /// `showTerminalProgress`.
    pub show_terminal_progress: bool,
}

/// `SETTINGS_DEFAULTS.images`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImagesDefaults {
    /// `autoResize`.
    pub auto_resize: bool,
    /// `blockImages`.
    pub block_images: bool,
}

/// `SETTINGS_DEFAULTS.markdown`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarkdownDefaults {
    /// `codeBlockIndent`.
    pub code_block_indent: &'static str,
    /// `mermaid`.
    pub mermaid: &'static str,
}

/// `SETTINGS_DEFAULTS.warnings`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarningsDefaults {
    /// `anthropicExtraUsage`.
    pub anthropic_extra_usage: bool,
}

/// `SETTINGS_DEFAULTS.notices`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoticesDefaults {
    /// `cacheMisses`.
    pub cache_misses: bool,
    /// `cacheWarming`.
    pub cache_warming: bool,
    /// `compactionCosts`.
    pub compaction_costs: bool,
    /// `reasoningDrops`.
    pub reasoning_drops: bool,
}

/// `SETTINGS_DEFAULTS.codemode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodemodeDefaults {
    /// `mode`.
    pub mode: &'static str,
    /// `inlineBudget`.
    pub inline_budget: i64,
}

/// `SETTINGS_DEFAULTS`.
pub static SETTINGS_DEFAULTS: SettingsDefaults = SettingsDefaults {
    transport: "auto",
    session_share_destination: "auto",
    steering_mode: "one-at-a-time",
    follow_up_mode: "one-at-a-time",
    compaction: CompactionDefaults {
        enabled: true,
        reserve_tokens: 16384,
        keep_recent_tokens: 20000,
    },
    branch_summary: BranchSummaryDefaults {
        reserve_tokens: 16384,
        skip_prompt: false,
    },
    retry: RetryDefaults {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 2000,
        max_agent_delay_ms: DEFAULT_MAX_AGENT_RETRY_DELAY_MS,
        provider: ProviderRetryDefaults {
            max_retry_delay_ms: 60000,
        },
    },
    hide_thinking_block: false,
    quiet_startup: false,
    default_project_trust: "ask",
    collapse_changelog: false,
    enable_analytics: false,
    enable_skill_commands: true,
    terminal: TerminalDefaults {
        show_images: true,
        image_width_cells: 60,
        clear_on_shrink: false,
        show_terminal_progress: false,
    },
    images: ImagesDefaults {
        auto_resize: true,
        block_images: false,
    },
    double_escape_action: "tree",
    tree_filter_mode: "default",
    editor_padding_x: 0,
    output_pad: 1,
    autocomplete_max_visible: 5,
    markdown: MarkdownDefaults {
        code_block_indent: "  ",
        mermaid: "streaming",
    },
    warnings: WarningsDefaults {
        anthropic_extra_usage: true,
    },
    notices: NoticesDefaults {
        cache_misses: false,
        cache_warming: false,
        compaction_costs: false,
        reasoning_drops: false,
    },
    codemode: CodemodeDefaults {
        mode: "on",
        inline_budget: 3000,
    },
    cache_warming: "idle",
    tui_mode: "fullscreen",
    fullscreen_exit_output: "transcript",
    fullscreen_scrollbar: "auto",
    fullscreen_copy_on_select: true,
    fullscreen_wheel_scroll_lines: "auto",
};

/// The defaults as a JSON document, which is what a settings merge operates on.
///
/// The typed struct above is what the schema and the accessors read. A settings *document* is not
/// validated, though: a key a later version adds, or a value of the wrong type, must round-trip
/// unchanged, and a typed struct would drop both. So the merge in `core::settings_manager` works on
/// this object, and the two forms are kept in step by `the_json_defaults_match_the_typed_ones`.
#[must_use]
pub fn settings_defaults_json() -> dpi_ai_core::JsonValue {
    let text = format!(
        r#"{{"transport":"{}","sessionShareDestination":"{}","steeringMode":"{}","followUpMode":"{}",
"compaction":{{"enabled":{},"reserveTokens":{},"keepRecentTokens":{}}},
"branchSummary":{{"reserveTokens":{},"skipPrompt":{}}},
"retry":{{"enabled":{},"maxRetries":{},"baseDelayMs":{},"maxAgentDelayMs":{},"provider":{{"maxRetryDelayMs":{}}}}},
"hideThinkingBlock":{},"quietStartup":{},"defaultProjectTrust":"{}","collapseChangelog":{},"enableAnalytics":{},"enableSkillCommands":{},
"terminal":{{"showImages":{},"imageWidthCells":{},"clearOnShrink":{},"showTerminalProgress":{}}},
"images":{{"autoResize":{},"blockImages":{}}},
"doubleEscapeAction":"{}","treeFilterMode":"{}","editorPaddingX":{},"outputPad":{},"autocompleteMaxVisible":{},
"markdown":{{"codeBlockIndent":"{}","mermaid":"{}"}},
"warnings":{{"anthropicExtraUsage":{}}},
"notices":{{"cacheMisses":{},"cacheWarming":{},"compactionCosts":{},"reasoningDrops":{}}},
"codemode":{{"mode":"{}","inlineBudget":{}}},
"cacheWarming":"{}","tuiMode":"{}","fullscreenExitOutput":"{}","fullscreenScrollbar":"{}","fullscreenCopyOnSelect":{},"fullscreenWheelScrollLines":"{}"}}"#,
        SETTINGS_DEFAULTS.transport,
        SETTINGS_DEFAULTS.session_share_destination,
        SETTINGS_DEFAULTS.steering_mode,
        SETTINGS_DEFAULTS.follow_up_mode,
        SETTINGS_DEFAULTS.compaction.enabled,
        SETTINGS_DEFAULTS.compaction.reserve_tokens,
        SETTINGS_DEFAULTS.compaction.keep_recent_tokens,
        SETTINGS_DEFAULTS.branch_summary.reserve_tokens,
        SETTINGS_DEFAULTS.branch_summary.skip_prompt,
        SETTINGS_DEFAULTS.retry.enabled,
        SETTINGS_DEFAULTS.retry.max_retries,
        SETTINGS_DEFAULTS.retry.base_delay_ms,
        SETTINGS_DEFAULTS.retry.max_agent_delay_ms,
        SETTINGS_DEFAULTS.retry.provider.max_retry_delay_ms,
        SETTINGS_DEFAULTS.hide_thinking_block,
        SETTINGS_DEFAULTS.quiet_startup,
        SETTINGS_DEFAULTS.default_project_trust,
        SETTINGS_DEFAULTS.collapse_changelog,
        SETTINGS_DEFAULTS.enable_analytics,
        SETTINGS_DEFAULTS.enable_skill_commands,
        SETTINGS_DEFAULTS.terminal.show_images,
        SETTINGS_DEFAULTS.terminal.image_width_cells,
        SETTINGS_DEFAULTS.terminal.clear_on_shrink,
        SETTINGS_DEFAULTS.terminal.show_terminal_progress,
        SETTINGS_DEFAULTS.images.auto_resize,
        SETTINGS_DEFAULTS.images.block_images,
        SETTINGS_DEFAULTS.double_escape_action,
        SETTINGS_DEFAULTS.tree_filter_mode,
        SETTINGS_DEFAULTS.editor_padding_x,
        SETTINGS_DEFAULTS.output_pad,
        SETTINGS_DEFAULTS.autocomplete_max_visible,
        SETTINGS_DEFAULTS.markdown.code_block_indent,
        SETTINGS_DEFAULTS.markdown.mermaid,
        SETTINGS_DEFAULTS.warnings.anthropic_extra_usage,
        SETTINGS_DEFAULTS.notices.cache_misses,
        SETTINGS_DEFAULTS.notices.cache_warming,
        SETTINGS_DEFAULTS.notices.compaction_costs,
        SETTINGS_DEFAULTS.notices.reasoning_drops,
        SETTINGS_DEFAULTS.codemode.mode,
        SETTINGS_DEFAULTS.codemode.inline_budget,
        SETTINGS_DEFAULTS.cache_warming,
        SETTINGS_DEFAULTS.tui_mode,
        SETTINGS_DEFAULTS.fullscreen_exit_output,
        SETTINGS_DEFAULTS.fullscreen_scrollbar,
        SETTINGS_DEFAULTS.fullscreen_copy_on_select,
        SETTINGS_DEFAULTS.fullscreen_wheel_scroll_lines,
    );
    serde_json::from_str(&text).expect("the defaults JSON is well formed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_retry_cap_matches_the_original_constant() {
        assert_eq!(SETTINGS_DEFAULTS.retry.max_agent_delay_ms, 60_000);
        assert_eq!(DEFAULT_MAX_AGENT_RETRY_DELAY_MS, 60_000);
    }

    #[test]
    fn the_code_block_indent_is_two_spaces() {
        assert_eq!(SETTINGS_DEFAULTS.markdown.code_block_indent, "  ");
    }
}
