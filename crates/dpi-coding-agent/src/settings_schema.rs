// The settings document (`settings.json`) as a schema, and the check `settings.json` is held to.
//
// `core/settings-schema.ts` builds the schema with TypeBox and exports it both as a validator
// (`Compile(SettingsSchema)`) and as the source of `schemas/settings.schema.json`. This module keeps
// that shape: [`settings_schema`] is the schema value, [`check_settings`] is `Check`, and
// [`settings_schema_json`] is what `JSON.stringify(SettingsSchema)` writes - which is the body of the
// generated artifact, before `scripts/generate-schemas.ts` adds `$id`/`$defs` and rewrites repeated
// shapes as `$ref`s.
//
// ## What is not declared here
//
// The original's exported interfaces (`CompactionSettings`, `TransportSetting`, `Settings`, ...) are
// `Static<typeof Schema>`: TypeScript extracts them from the schema, and at runtime nothing exists.
// This port does not declare a second Rust type per interface. A hand-written struct would be a
// second definition of the same document with no consumer to check it against - `core/settings-manager.ts`,
// the only reader, is excluded from this crate as TUI-reachable - and a reader would have to diff two
// shapes by eye. The schema below is the definition, and the oracle compares it against the
// original's `JSON.stringify` text, so it cannot drift.
//
// `additionalProperties: true` is why an unknown member (a legacy key, or a member written by a newer
// version) is accepted rather than rejected: the original reads `settings.json` with the schema as a
// guard, not as a filter.

use std::sync::OnceLock;

use dpi_ai_core::JsonValue;

use crate::settings_defaults::SETTINGS_DEFAULTS;
use crate::typebox::{self, Schema, optional, required};

/// `MODEL_THINKING_LEVELS` from `@earendil-works/pi-ai/providers/model-schema`, in the order
/// `ModelThinkingLevelSchema` enumerates them.
pub const MODEL_THINKING_LEVELS: [&str; 7] =
    ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The settings schema, built once, as the original builds it once at module load.
#[must_use]
pub fn settings_schema() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(build_settings_schema)
}

/// `Compile(SettingsSchema).Check(value)`.
#[must_use]
pub fn check_settings(value: &JsonValue) -> bool {
    typebox::check(settings_schema(), value)
}

/// `JSON.stringify(SettingsSchema)`: the schema as the generated artifact states it.
#[must_use]
pub fn settings_schema_json() -> JsonValue {
    typebox::to_json_schema(settings_schema())
}

/// The schema's root object.
fn build_settings_schema() -> Schema {
    Schema::open_object(vec![
        optional(
            "$schema",
            Schema::string().described("JSON Schema reference."),
        ),
        optional("lastChangelogVersion", Schema::string()),
        optional(
            "extensionChangelogVersions",
            Schema::record(Schema::string())
                .described("Last seen changelog version per extension package."),
        ),
        optional("defaultProvider", Schema::string()),
        optional("defaultModel", Schema::string()),
        optional("defaultThinkingLevel", model_thinking_level()),
        optional(
            "modelThinkingLevels",
            Schema::record(model_thinking_level()).described(
                "Per-model default thinking level overrides keyed by \"provider/modelId\".",
            ),
        ),
        optional(
            "transport",
            Schema::union(vec![
                Schema::literal("auto"),
                Schema::literal("sse"),
                Schema::literal("websocket"),
                Schema::literal("websocket-cached"),
            ])
            .defaulted(SETTINGS_DEFAULTS.transport),
        ),
        optional(
            "sessionShareDestination",
            Schema::union(vec![
                Schema::literal("auto"),
                Schema::literal("gist"),
                Schema::literal("radius"),
            ])
            .described(
                "Destination used by /share. \"auto\" uses Radius when authenticated and otherwise creates a GitHub gist.",
            )
            .defaulted(SETTINGS_DEFAULTS.session_share_destination),
        ),
        optional(
            "steeringMode",
            one_at_a_time().defaulted(SETTINGS_DEFAULTS.steering_mode),
        ),
        optional(
            "followUpMode",
            one_at_a_time().defaulted(SETTINGS_DEFAULTS.follow_up_mode),
        ),
        optional("theme", Schema::string()),
        optional("compaction", compaction_settings()),
        optional("branchSummary", branch_summary_settings()),
        optional("retry", retry_settings()),
        optional(
            "hideThinkingBlock",
            Schema::boolean().defaulted(SETTINGS_DEFAULTS.hide_thinking_block),
        ),
        optional(
            "externalEditor",
            Schema::string()
                .described("Command for Ctrl+G external editor; takes precedence over VISUAL and EDITOR."),
        ),
        optional(
            "shellPath",
            Schema::string().described(
                "Custom shell path, for example for Cygwin on Windows, with support for leading ~ expansion.",
            ),
        ),
        optional(
            "quietStartup",
            Schema::union(vec![Schema::boolean(), Schema::literal("header")])
                .described(
                    "When true, hide all startup output. When \"header\", keep only the startup header.",
                )
                .defaulted(SETTINGS_DEFAULTS.quiet_startup),
        ),
        optional(
            "defaultProjectTrust",
            Schema::union(vec![
                Schema::literal("ask"),
                Schema::literal("always"),
                Schema::literal("never"),
            ])
            .described("Global setting only.")
            .defaulted(SETTINGS_DEFAULTS.default_project_trust),
        ),
        optional(
            "shellCommandPrefix",
            Schema::string().described(
                "Prefix prepended to every bash command, for example to enable shell aliases.",
            ),
        ),
        optional(
            "npmCommand",
            Schema::array(Schema::string()).described(
                "Command used for npm package lookup and installation, in argv form such as [\"mise\", \"exec\", \"node@20\", \"--\", \"npm\"].",
            ),
        ),
        optional(
            "selfUpdateCommand",
            Schema::array(Schema::string())
                .min_items(1.0)
                .described(
                    "Command `dpi update` runs to update dpi itself, in argv form such as [\"mise\", \"use\", \"-g\", \"npm:{packageName}@{version}\"]. Placeholders: {packageName}, {version}, {installSpec}. DPI_SELF_UPDATE_COMMAND takes precedence. Global setting only.",
                ),
        ),
        optional(
            "collapseChangelog",
            Schema::boolean()
                .described("Show the condensed changelog after update; use /changelog for the full changelog.")
                .defaulted(SETTINGS_DEFAULTS.collapse_changelog),
        ),
        optional(
            "enableAnalytics",
            Schema::boolean()
                .described("Opt in to analytics data sharing.")
                .defaulted(SETTINGS_DEFAULTS.enable_analytics),
        ),
        optional(
            "trackingId",
            Schema::string()
                .described("Analytics tracking identifier, generated when analytics is enabled."),
        ),
        optional(
            "packages",
            Schema::array(package_source()).described(
                "npm or git package sources, as strings or objects with resource filtering.",
            ),
        ),
        optional(
            "extensions",
            Schema::array(Schema::string()).described("Local extension file paths or directories."),
        ),
        optional(
            "deviceId",
            Schema::string().described(
                "Stable installation UUID, generated when authentication first needs it. Global only.",
            ),
        ),
        optional("skills", skills_input()),
        optional(
            "prompts",
            Schema::array(Schema::string())
                .described("Local prompt template file paths or directories."),
        ),
        optional(
            "themes",
            Schema::array(Schema::string()).described("Local theme file paths or directories."),
        ),
        optional(
            "enableSkillCommands",
            Schema::boolean()
                .described("Register skills as /skill:name commands.")
                .defaulted(SETTINGS_DEFAULTS.enable_skill_commands),
        ),
        optional("terminal", terminal_settings()),
        optional("images", image_settings()),
        optional(
            "enabledModels",
            Schema::array(Schema::string()).described(
                "Model patterns for cycling, in the same format as the --models CLI flag.",
            ),
        ),
        optional(
            "defaultTools",
            Schema::array(Schema::string()).described(
                "Initial tool selection. Plain names replace the inherited selection; +name and -name entries add or remove tools.",
            ),
        ),
        optional(
            "doubleEscapeAction",
            Schema::union(vec![
                Schema::literal("fork"),
                Schema::literal("tree"),
                Schema::literal("none"),
            ])
            .described("Action for double-escape with an empty editor.")
            .defaulted(SETTINGS_DEFAULTS.double_escape_action),
        ),
        optional(
            "treeFilterMode",
            Schema::union(vec![
                Schema::literal("default"),
                Schema::literal("no-tools"),
                Schema::literal("user-only"),
                Schema::literal("labeled-only"),
                Schema::literal("all"),
            ])
            .described("Default filter when opening /tree.")
            .defaulted(SETTINGS_DEFAULTS.tree_filter_mode),
        ),
        optional(
            "thinkingBudgets",
            thinking_budgets_settings()
                .described("Custom token budgets for thinking levels."),
        ),
        optional(
            "editorPaddingX",
            Schema::number()
                .described("Horizontal padding for the input editor.")
                .defaulted(SETTINGS_DEFAULTS.editor_padding_x),
        ),
        optional(
            "outputPad",
            Schema::union(vec![Schema::literal(0_i64), Schema::literal(1_i64)])
                .described("Horizontal padding for transcript content.")
                .defaulted(SETTINGS_DEFAULTS.output_pad),
        ),
        optional(
            "autocompleteMaxVisible",
            Schema::number()
                .described("Maximum visible items in the autocomplete dropdown.")
                .defaulted(SETTINGS_DEFAULTS.autocomplete_max_visible),
        ),
        optional(
            "showHardwareCursor",
            Schema::boolean()
                .described("Show the terminal cursor while still positioning it for IME."),
        ),
        optional("markdown", markdown_settings()),
        optional("warnings", warning_settings()),
        optional("notices", notice_settings()),
        optional("codemode", codemode_settings()),
        optional(
            "sessionDir",
            Schema::string().described(
                "Custom session storage directory, in the same format as the --session-dir CLI flag.",
            ),
        ),
        optional(
            "httpProxy",
            Schema::string().described(
                "Proxy URL applied as HTTP_PROXY and HTTPS_PROXY for dpi-managed HTTP clients.",
            ),
        ),
        optional(
            "httpIdleTimeoutMs",
            timeout_setting(
                "HTTP header or body idle timeout in milliseconds; 0 or \"disabled\" disables it.",
            ),
        ),
        optional(
            "cacheWarming",
            Schema::union(vec![
                Schema::literal("off"),
                Schema::literal("streaming"),
                Schema::literal("idle"),
            ])
            .described(
                "Cache-warming profile. \"idle\" also warms between agent runs. Global only because each refresh costs money.",
            )
            .defaulted(SETTINGS_DEFAULTS.cache_warming),
        ),
        optional(
            "websocketConnectTimeoutMs",
            timeout_setting(
                "WebSocket connect or open handshake timeout in milliseconds; 0 or \"disabled\" disables it.",
            ),
        ),
        optional(
            "tuiMode",
            Schema::union(vec![Schema::literal("regular"), Schema::literal("fullscreen")])
                .defaulted(SETTINGS_DEFAULTS.tui_mode),
        ),
        optional(
            "fullscreenExitOutput",
            Schema::union(vec![
                Schema::literal("transcript"),
                Schema::literal("resume-hint"),
            ])
            .described("No effect in regular TUI mode.")
            .defaulted(SETTINGS_DEFAULTS.fullscreen_exit_output),
        ),
        optional(
            "fullscreenScrollbar",
            Schema::union(vec![
                Schema::literal("auto"),
                Schema::literal("always"),
                Schema::literal("hidden"),
            ])
            .described("No effect in regular TUI mode.")
            .defaulted(SETTINGS_DEFAULTS.fullscreen_scrollbar),
        ),
        optional(
            "fullscreenCopyOnSelect",
            Schema::boolean()
                .described("No effect in regular TUI mode.")
                .defaulted(SETTINGS_DEFAULTS.fullscreen_copy_on_select),
        ),
        optional(
            "fullscreenWheelScrollLines",
            Schema::union(vec![Schema::number(), Schema::literal("auto")])
                .described(
                    "Lines scrolled per wheel event in fullscreen mode; numeric values are clamped from 1 to 100.",
                )
                .defaulted(SETTINGS_DEFAULTS.fullscreen_wheel_scroll_lines),
        ),
        optional(
            "queueMode",
            one_at_a_time()
                .described("Legacy setting migrated to steeringMode.")
                .deprecated(),
        ),
        optional(
            "websockets",
            Schema::boolean()
                .described("Legacy setting migrated to transport.")
                .deprecated(),
        ),
        optional(
            "showCacheMissNotices",
            Schema::boolean()
                .described("Legacy setting migrated to notices.")
                .deprecated(),
        ),
    ])
}

/// `ModelThinkingLevelSchema`: the enum the artifact rewrites as `$ref: #/$defs/ModelThinkingLevel`.
fn model_thinking_level() -> Schema {
    Schema::enumeration(MODEL_THINKING_LEVELS.to_vec())
}

/// `? | "one-at-a-time"`, which five settings share.
fn one_at_a_time() -> Schema {
    Schema::union(vec![
        Schema::literal("all"),
        Schema::literal("one-at-a-time"),
    ])
}

/// `nonNegativeSafeInteger(options)`.
fn non_negative_safe_integer() -> Schema {
    Schema::integer()
        .minimum(0.0)
        .maximum(typebox::MAX_SAFE_INTEGER)
}

/// `timeoutSetting(options)`: a non-negative number of milliseconds, or `"disabled"`.
fn timeout_setting(description: &'static str) -> Schema {
    Schema::union(vec![
        Schema::number().minimum(0.0),
        Schema::literal("disabled"),
    ])
    .described(description)
}

/// `CompactionSettingsSchema`.
fn compaction_settings() -> Schema {
    let model_override = Schema::object(vec![
        optional("reserveTokens", non_negative_safe_integer()),
        optional("keepRecentTokens", non_negative_safe_integer()),
    ]);
    let compaction = &SETTINGS_DEFAULTS.compaction;
    Schema::object(vec![
        optional("enabled", Schema::boolean().defaulted(compaction.enabled)),
        optional(
            "reserveTokens",
            non_negative_safe_integer().defaulted(compaction.reserve_tokens),
        ),
        optional(
            "keepRecentTokens",
            non_negative_safe_integer().defaulted(compaction.keep_recent_tokens),
        ),
        optional(
            "modelOverrides",
            Schema::record(model_override)
                .described("Per-model overrides keyed by exact \"provider/modelId\" strings."),
        ),
    ])
}

/// `BranchSummarySettingsSchema`.
fn branch_summary_settings() -> Schema {
    let defaults = &SETTINGS_DEFAULTS.branch_summary;
    Schema::object(vec![
        optional(
            "reserveTokens",
            Schema::number()
                .described("Tokens reserved for the prompt and LLM response.")
                .defaulted(defaults.reserve_tokens),
        ),
        optional(
            "skipPrompt",
            Schema::boolean()
                .described(
                    "When true, skips the \"Summarize branch?\" prompt and defaults to no summary.",
                )
                .defaulted(defaults.skip_prompt),
        ),
    ])
}

/// `RetrySettingsSchema`, including the deprecated `maxDelayMs` it keeps for old files.
fn retry_settings() -> Schema {
    let defaults = &SETTINGS_DEFAULTS.retry;
    Schema::object(vec![
        optional("enabled", Schema::boolean().defaulted(defaults.enabled)),
        optional(
            "maxRetries",
            Schema::number().defaulted(defaults.max_retries),
        ),
        optional(
            "baseDelayMs",
            Schema::number()
                .described("Exponential backoff base delay in milliseconds: 2s, 4s, 8s.")
                .defaulted(defaults.base_delay_ms),
        ),
        optional(
            "maxAgentDelayMs",
            Schema::number().defaulted(defaults.max_agent_delay_ms),
        ),
        optional("provider", provider_retry_settings()),
        optional(
            "maxDelayMs",
            Schema::number()
                .described("Legacy retry delay setting. Use provider.maxRetryDelayMs instead.")
                .deprecated(),
        ),
    ])
}

/// `ProviderRetrySettingsSchema`.
fn provider_retry_settings() -> Schema {
    Schema::object(vec![
        optional(
            "timeoutMs",
            Schema::number().described("SDK or provider request timeout in milliseconds."),
        ),
        optional(
            "maxRetries",
            Schema::number().described("SDK or provider retry attempts."),
        ),
        optional(
            "maxRetryDelayMs",
            Schema::number()
                .described("Maximum server-requested delay before failing.")
                .defaulted(SETTINGS_DEFAULTS.retry.provider.max_retry_delay_ms),
        ),
    ])
}

/// `TerminalSettingsSchema`.
fn terminal_settings() -> Schema {
    let defaults = &SETTINGS_DEFAULTS.terminal;
    Schema::object(vec![
        optional(
            "showImages",
            Schema::boolean()
                .described("Show images when the terminal supports them.")
                .defaulted(defaults.show_images),
        ),
        optional(
            "imageWidthCells",
            Schema::number()
                .described("Preferred inline image width in terminal cells.")
                .defaulted(defaults.image_width_cells),
        ),
        optional(
            "clearOnShrink",
            Schema::boolean()
                .described("Clear empty rows when content shrinks.")
                .defaulted(defaults.clear_on_shrink),
        ),
        optional(
            "showTerminalProgress",
            Schema::boolean()
                .described("Show OSC 9;4 terminal progress indicators.")
                .defaulted(defaults.show_terminal_progress),
        ),
        optional(
            "hyperlinks",
            Schema::union(vec![Schema::boolean(), Schema::literal("auto")]),
        ),
        optional(
            "images",
            Schema::union(vec![
                Schema::literal("kitty"),
                Schema::literal("iterm2"),
                Schema::literal("auto"),
                Schema::literal(false),
            ]),
        ),
        optional(
            "trueColor",
            Schema::union(vec![Schema::boolean(), Schema::literal("auto")]),
        ),
    ])
}

/// `ImageSettingsSchema`.
fn image_settings() -> Schema {
    let defaults = &SETTINGS_DEFAULTS.images;
    Schema::object(vec![
        optional(
            "autoResize",
            Schema::boolean()
                .described("Resize images to 2000x2000 maximum for better model compatibility.")
                .defaulted(defaults.auto_resize),
        ),
        optional(
            "blockImages",
            Schema::boolean()
                .described("When true, prevents all images from being sent to LLM providers.")
                .defaulted(defaults.block_images),
        ),
    ])
}

/// `thinkingBudgetsSettings(options)`.
fn thinking_budgets_settings() -> Schema {
    Schema::object(vec![
        optional("minimal", Schema::number()),
        optional("low", Schema::number()),
        optional("medium", Schema::number()),
        optional("high", Schema::number()),
    ])
}

/// `MarkdownSettingsSchema`.
fn markdown_settings() -> Schema {
    let defaults = &SETTINGS_DEFAULTS.markdown;
    Schema::object(vec![
        optional(
            "codeBlockIndent",
            Schema::string().defaulted(defaults.code_block_indent),
        ),
        optional(
            "mermaid",
            Schema::union(vec![
                Schema::literal("off"),
                Schema::literal("final"),
                Schema::literal("streaming"),
            ])
            .defaulted(defaults.mermaid),
        ),
    ])
}

/// `WarningSettingsSchema`.
fn warning_settings() -> Schema {
    Schema::object(vec![optional(
        "anthropicExtraUsage",
        Schema::boolean().defaulted(SETTINGS_DEFAULTS.warnings.anthropic_extra_usage),
    )])
}

/// `NoticeSettingsSchema`.
fn notice_settings() -> Schema {
    let defaults = &SETTINGS_DEFAULTS.notices;
    Schema::object(vec![
        optional(
            "cacheMisses",
            Schema::boolean()
                .described(
                    "Show a notice when a response re-bills a significant part of the prompt cache.",
                )
                .defaulted(defaults.cache_misses),
        ),
        optional(
            "cacheWarming",
            Schema::boolean()
                .described("Show the cost of cache warming requests.")
                .defaulted(defaults.cache_warming),
        ),
        optional(
            "compactionCosts",
            Schema::boolean()
                .described("Show the cost of compactions and branch summaries.")
                .defaulted(defaults.compaction_costs),
        ),
        optional(
            "reasoningDrops",
            Schema::boolean()
                .described("Show a notice when a provider drops reasoning items from a request.")
                .defaulted(defaults.reasoning_drops),
        ),
    ])
}

/// `CodemodeSettingsSchema`.
fn codemode_settings() -> Schema {
    let defaults = &SETTINGS_DEFAULTS.codemode;
    Schema::object(vec![
        optional(
            "mode",
            Schema::union(vec![Schema::literal("on"), Schema::literal("only")])
                .described(
                    "How codemode presents tools. \"on\" keeps direct tools declared and annotates tools callable from scripts; codemode lists only tools without direct exposure. \"only\" lists every script-callable tool in codemode and does not declare active direct tools.",
                )
                .defaulted(defaults.mode),
        ),
        optional(
            "inlineBudget",
            Schema::number()
                .minimum(0.0)
                .described("Estimated tokens available for inline codemode tool declarations.")
                .defaulted(defaults.inline_budget),
        ),
    ])
}

/// `PackageSourceSchema`: a bare package string or an object that filters its resources.
fn package_source() -> Schema {
    Schema::union(vec![
        Schema::string().described("Load all resources from the package."),
        Schema::object(vec![
            required("source", Schema::string()),
            optional(
                "autoload",
                Schema::boolean()
                    .described("When false, start empty and only apply explicit resource patterns."),
            ),
            optional("extensions", Schema::array(Schema::string())),
            optional("skills", Schema::array(Schema::string())),
            optional("prompts", Schema::array(Schema::string())),
            optional("themes", Schema::array(Schema::string())),
        ]),
    ])
    .described(
        "Package source for npm or git packages. Use the string form to load all resources or the object form to filter resources.",
    )
}

/// `SkillsInputSchema`: a list of paths, or the deprecated settings object.
fn skills_input() -> Schema {
    Schema::union(vec![
        Schema::array(Schema::string()),
        Schema::object(vec![
            optional("enableSkillCommands", Schema::boolean()),
            optional("customDirectories", Schema::array(Schema::string())),
        ])
        .deprecated(),
    ])
    .described("Local skill file paths or directories.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> JsonValue {
        JsonValue::parse(text).expect("the test text is JSON")
    }

    #[test]
    fn an_empty_document_is_valid_and_an_unknown_member_is_allowed() {
        assert!(check_settings(&value("{}")));
        assert!(check_settings(&value(r#"{"unknownMember":{"nested":1}}"#)));
    }

    #[test]
    fn a_mistyped_member_is_rejected() {
        assert!(!check_settings(&value(r#"{"theme":5}"#)));
        assert!(!check_settings(&value(
            r#"{"compaction":{"enabled":"yes"}}"#
        )));
        assert!(!check_settings(&value(r#"{"outputPad":2}"#)));
        assert!(!check_settings(&value(
            r#"{"defaultThinkingLevel":"ultra"}"#
        )));
    }

    #[test]
    fn the_root_must_be_an_object() {
        assert!(!check_settings(&value("null")));
        assert!(!check_settings(&value("[]")));
    }

    #[test]
    fn a_legacy_member_is_still_accepted() {
        assert!(check_settings(&value(r#"{"queueMode":"one-at-a-time"}"#)));
        assert!(check_settings(&value(r#"{"websockets":true}"#)));
    }

    #[test]
    fn the_schema_states_its_root_as_open() {
        let json = settings_schema_json();
        assert_eq!(json.get("type").and_then(JsonValue::as_str), Some("object"));
        assert_eq!(
            json.get("additionalProperties")
                .and_then(JsonValue::as_bool),
            Some(true)
        );
        let properties = json
            .get("properties")
            .and_then(JsonValue::as_object)
            .expect("the root has properties");
        assert_eq!(properties.len(), 61);
    }
}
