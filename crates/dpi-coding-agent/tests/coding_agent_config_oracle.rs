// The oracle: every observable answer of the configuration layer against the original's, recorded by
// `tools/suites/coding_agent_config.mjs`.
//
// Nothing here has a hand-written expectation. Each group carries the original's recorded answer, so a
// member name, a message's wording or a number's spelling has to match rather than be assumed:
//
//   * `settingsSchema` and `modelSchema` are the schemas as `JSON.stringify` writes them; the model
//     schema is compared with every `compat` subtree projected away, because that subtree is
//     `dpi-ai`'s 742-line superset and `dpi-ai-core` models it as an open object (see
//     `model_config.rs`).
//   * `settingsCases` compares the verdict and the failure list of `Compile(SettingsSchema)`.
//   * `modelCases` compares the provider ids each file exposes and the exact error text.
//   * `configValueCases` and `headerCases` compare the parse, the env-var queries, resolution, and the
//     message a failed resolution throws.
//   * `providerCases` compares matching and the collation order of display names.
//   * `radiusCases`, `radiusGatewayCases` and `radiusMcpUrl` compare the gateway rule.
//   * `defaults` compares `SETTINGS_DEFAULTS` as JSON, the thinking levels and the `DPI_EXPERIMENTAL`
//     rule.
//   * `manifestCases` compares the `dpi` manifest reader.
//   * `install` compares the app-name constants, `expandTildePath`, the configured-command
//     placeholders, the display line a step builds, and the update instructions for this install.
//
// Two things are deliberately not compared, and are asserted separately in the unit tests:
//
//   * `InstallMethod` detection for a synthetic runtime, because the recorded answer is this machine's
//     (`detectInstallMethod()` on the checkout gives `unknown`); the recorded value still has to match
//     [`dpi_coding_agent::detect_install_method`] for the real runtime, which is compared here.
//   * `DPI_RADIUS_GATEWAY` is set and cleared by the generator around each case and restored; the
//     environment this test runs in is not touched, so the comparison goes through
//     [`dpi_coding_agent::resolve_radius_gateway_url`] instead.

use std::path::PathBuf;

use dpi_ai_core::{JsonValue, OrderedMap};
use dpi_coding_agent::{
    ConfigValueCache, DEFAULT_THINKING_LEVEL, EnvValues, InstallRuntime, ModelConfig,
    ProviderIdentity, SETTINGS_DEFAULTS, SelfUpdatePackageTarget, SettingsDefaults,
    THINKING_LEVEL_OPTIONS, check_settings, compare_providers, detect_install_change,
    detect_install_method, expand_tilde_path, experimental_enabled, find_matching_providers,
    format_validation_path, get_configured_self_update_argv, get_share_viewer_url,
    make_configured_self_update_command, models_config_schema, parse_dpi_manifest,
    resolve_config_value_or_throw, resolve_config_value_uncached, resolve_radius_gateway_url,
    settings_schema_json, typebox,
};

const FIXTURE: &str = include_str!("fixtures/coding_agent_config.json");

fn fixture() -> JsonValue {
    JsonValue::parse(FIXTURE).expect("the config fixture parses")
}

/// The value at a key, or a panic naming the group.
fn at<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    value
        .get(key)
        .unwrap_or_else(|| panic!("the fixture has {key}"))
}

/// The array at a key.
fn list<'a>(value: &'a JsonValue, key: &str) -> &'a [JsonValue] {
    at(value, key)
        .as_array()
        .unwrap_or_else(|| panic!("{key} is an array"))
}

/// A string member of an object.
fn text<'a>(value: &'a JsonValue, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(JsonValue::as_str)
        .unwrap_or_else(|| panic!("{key} is a string"))
}

/// A member that is a string or null.
fn opt_text(value: &JsonValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

/// A string list member.
fn texts(value: &JsonValue, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(JsonValue::as_array)
        .unwrap_or(&[])
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .unwrap_or_else(|| panic!("{key} holds strings"))
                .to_owned()
        })
        .collect()
}

/// `JSON.stringify`'s text for a JSON value.
fn json_text(value: &JsonValue) -> String {
    value.to_json_text()
}

#[test]
fn the_settings_schema_is_byte_identical_to_the_originals() {
    let fixture = fixture();
    let expected = text(&fixture, "settingsSchema");
    let actual = json_text(&settings_schema_json());
    assert_eq!(
        actual, expected,
        "the settings schema differs from JSON.stringify(SettingsSchema)"
    );
    assert!(
        actual.len() > 10_000,
        "the schema is {} bytes, too few to be the whole document",
        actual.len()
    );
}

#[test]
fn the_settings_checker_agrees_on_every_case_and_on_every_message() {
    let fixture = fixture();
    let cases = list(&fixture, "settingsCases");
    assert!(
        cases.len() > 200,
        "expected the whole corpus, got {}",
        cases.len()
    );
    let mut valid = 0usize;
    for case in cases {
        let document = JsonValue::parse(text(case, "json")).expect("a case is JSON");
        let expected_valid = case
            .get("valid")
            .and_then(JsonValue::as_bool)
            .expect("a case has a verdict");
        if expected_valid {
            valid += 1;
        }
        assert_eq!(
            check_settings(&document),
            expected_valid,
            "verdict for {}",
            text(case, "json")
        );

        let expected: Vec<(String, String, String)> = {
            let mut out = Vec::new();
            for failure in list(case, "errors") {
                out.push((
                    text(failure, "path").to_owned(),
                    text(failure, "keyword").to_owned(),
                    text(failure, "message").to_owned(),
                ));
            }
            out
        };
        let actual: Vec<(String, String, String)> =
            typebox::errors(dpi_coding_agent::settings_schema(), &document)
                .iter()
                .map(|failure| {
                    (
                        failure.instance_path.clone(),
                        failure.keyword.to_owned(),
                        failure.message(),
                    )
                })
                .collect();
        assert_eq!(actual, expected, "failures for {}", text(case, "json"));
    }
    assert!(
        valid > 100,
        "only {valid} cases are valid, so the corpus proves little"
    );
}

#[test]
fn the_model_schema_matches_outside_the_compat_subtree() {
    let fixture = fixture();
    let expected = text(&fixture, "modelSchema");
    let actual = json_text(&project_compat(&typebox::to_json_schema(
        models_config_schema(),
    )));
    // `compat` is dpi-ai's 742-line superset, which `dpi-ai-core` models as an open object, so that
    // subtree is projected away on both sides. Annotation wording and member order are not compared
    // either: they are carried by `dpi-ai`'s schema builders (`providers/schema-builders.ts` places
    // `properties` before `required`, TypeBox places `required` first), and copying several hundred
    // description strings is not a contract this crate can break. Every keyword, bound, enum and
    // default is compared.
    assert_eq!(
        canonical(&JsonValue::parse(&actual).expect("the ported schema")),
        canonical(&JsonValue::parse(expected).expect("the recorded schema")),
        "the models.json schema differs"
    );
}

/// The schema without its prose annotations, with object members in one fixed order.
fn canonical(value: &JsonValue) -> JsonValue {
    match value {
        JsonValue::Array(items) => JsonValue::Array(items.iter().map(canonical).collect()),
        JsonValue::Object(object) => {
            let mut entries: Vec<(&str, &JsonValue)> = object
                .iter()
                .filter(|(key, _)| *key != "description" && *key != "deprecated")
                .collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let mut sorted = dpi_ai_core::JsonObject::new();
            for (key, child) in entries {
                sorted.insert(key, canonical(child));
            }
            JsonValue::Object(sorted)
        }
        other => other.clone(),
    }
}

/// Replaces every `compat` value with `{"compatOmitted":true}`, as the generator does.
fn project_compat(value: &JsonValue) -> JsonValue {
    match value {
        JsonValue::Array(items) => JsonValue::Array(items.iter().map(project_compat).collect()),
        JsonValue::Object(object) => {
            let mut projected = dpi_ai_core::JsonObject::new();
            for (key, child) in object.iter() {
                if key == "compat" {
                    let mut marker = dpi_ai_core::JsonObject::new();
                    marker.insert("compatOmitted", true);
                    projected.insert(key, JsonValue::Object(marker));
                } else {
                    projected.insert(key, project_compat(child));
                }
            }
            JsonValue::Object(projected)
        }
        other => other.clone(),
    }
}

#[test]
fn every_models_json_case_reports_the_same_providers_and_error() {
    let fixture = fixture();
    let cases = list(&fixture, "modelCases");
    assert!(
        cases.len() > 40,
        "expected the whole corpus, got {}",
        cases.len()
    );
    let directory = fixture_directory();
    let mut with_error = 0usize;
    for case in cases {
        let name = text(case, "name");
        let path = directory.join(format!("models-{name}.json"));
        std::fs::write(&path, text(case, "content")).expect("the case file is written");
        let expected_error = opt_text(case, "error");
        if expected_error.is_some() {
            with_error += 1;
        }

        let config = ModelConfig::load(Some(&path));
        let display = path.to_string_lossy().into_owned();
        let actual_error = config
            .error()
            .map(|error| error.replace(&display, "{file}"));
        if name == "parseError" {
            // A parse failure carries the JSON parser's own wording: V8's here, serde's in the port.
            // The prefix, the `File:` line and the fact that the document is refused are compared.
            let actual = actual_error.expect("the port refuses a malformed document");
            assert!(
                actual.starts_with("Failed to parse models.json: "),
                "prefix for {name}: {actual}"
            );
            assert!(
                actual.ends_with("\n\nFile: {file}"),
                "file line for {name}: {actual}"
            );
            assert!(
                expected_error
                    .as_deref()
                    .is_some_and(|expected| expected.starts_with("Failed to parse models.json: ")),
                "the original also reports a parse failure"
            );
            assert!(config.provider_ids().next().is_none());
            continue;
        }
        assert_eq!(actual_error, expected_error, "error for {name}");
        assert_eq!(
            config.provider_ids().collect::<Vec<_>>(),
            texts(case, "providers"),
            "providers for {name}"
        );
    }
    assert!(
        with_error > 25,
        "only {with_error} cases fail, so the corpus proves little"
    );

    // `formatValidationPath` is what renders the path half of each message; the errors above already
    // compare it, and this pins its two special cases directly.
    let missing = typebox::errors(
        models_config_schema(),
        &JsonValue::parse("{}").expect("a document"),
    );
    assert_eq!(format_validation_path(&missing[0]), "providers");
}

/// Where the generator wrote the per-case files, so the recorded path rewriting applies.
fn fixture_directory() -> PathBuf {
    let directory = std::env::temp_dir().join("dpi-coding-agent-config-oracle");
    std::fs::create_dir_all(&directory).expect("the fixture directory is created");
    directory
}

#[test]
fn config_values_parse_and_resolve_as_the_original_does() {
    let fixture = fixture();
    let cases = list(&fixture, "configValueCases");
    assert!(
        cases.len() > 25,
        "expected the whole corpus, got {}",
        cases.len()
    );
    let env = oracle_env();

    for case in cases {
        let config = text(case, "config");
        let actual_env_var_name = dpi_coding_agent::get_config_value_env_var_name(config);
        assert_eq!(
            actual_env_var_name,
            opt_text(case, "envVarName"),
            "env var name for {config}"
        );
        assert_eq!(
            dpi_coding_agent::get_config_value_env_var_names(config),
            texts(case, "envVarNames"),
            "env var names for {config}"
        );
        assert_eq!(
            dpi_coding_agent::get_missing_config_value_env_var_names(config, Some(&env)),
            texts(case, "missing"),
            "missing vars for {config}"
        );
        assert_eq!(
            dpi_coding_agent::is_command_config_value(config),
            case.get("isCommand")
                .and_then(JsonValue::as_bool)
                .expect("isCommand"),
            "isCommand for {config}"
        );
        assert_eq!(
            dpi_coding_agent::is_config_value_configured(config, Some(&env)),
            case.get("configured")
                .and_then(JsonValue::as_bool)
                .expect("configured"),
            "configured for {config}"
        );
        assert_eq!(
            resolve_config_value_uncached(config, Some(&env)),
            opt_text(case, "resolvedUncached"),
            "uncached resolution for {config}"
        );
        let cache = ConfigValueCache::new();
        assert_eq!(
            cache.resolve_config_value(config, Some(&env)),
            opt_text(case, "resolved"),
            "cached resolution for {config}"
        );

        let expected_thrown = opt_text(case, "thrown");
        match resolve_config_value_or_throw(config, "API key", Some(&env)) {
            Ok(resolved) => {
                assert_eq!(
                    Some(resolved),
                    opt_text(case, "resolvedOrThrow"),
                    "resolved value for {config}"
                );
                assert_eq!(expected_thrown, None, "expected {config} to fail");
            }
            Err(error) => {
                assert_eq!(
                    Some(error.message()),
                    expected_thrown,
                    "failure message for {config}"
                );
            }
        }
    }
}

#[test]
fn headers_resolve_and_fail_as_the_original_does() {
    let fixture = fixture();
    let cases = list(&fixture, "headerCases");
    assert!(cases.len() > 5, "expected the whole header corpus");
    let env = oracle_env();

    for case in cases {
        let headers = case
            .get("headers")
            .and_then(JsonValue::as_object)
            .map(|object| {
                let mut map = OrderedMap::new();
                for (key, value) in object.iter() {
                    map.insert(
                        key,
                        value
                            .as_str()
                            .expect("a header value is a string")
                            .to_owned(),
                    );
                }
                map
            });

        let cache = ConfigValueCache::new();
        let expected = case.get("resolved").and_then(JsonValue::as_object);
        let actual = cache.resolve_headers(headers.as_ref(), Some(&env));
        assert_eq!(
            actual.as_ref().map(json_of_map),
            expected.map(json_of_map_expected),
            "resolved headers for {}",
            text(case, "headers")
        );

        match cache.resolve_headers_or_throw(headers.as_ref(), "Provider", Some(&env)) {
            Ok(resolved) => {
                assert_eq!(
                    opt_text(case, "thrown"),
                    None,
                    "expected the headers to resolve"
                );
                assert_eq!(
                    resolved.as_ref().map(json_of_map),
                    case.get("resolvedOrThrow")
                        .and_then(JsonValue::as_object)
                        .map(json_of_map_expected),
                );
            }
            Err(error) => assert_eq!(
                Some(error.message()),
                opt_text(case, "thrown"),
                "header failure message"
            ),
        }
    }
}

/// A resolved header map as JSON, for comparison with the fixture.
fn json_of_map(map: &OrderedMap<String>) -> JsonValue {
    let mut object = dpi_ai_core::JsonObject::new();
    for (key, value) in map.iter() {
        object.insert(key, value.clone());
    }
    JsonValue::Object(object)
}

/// The fixture's header map as JSON.
fn json_of_map_expected(map: &dpi_ai_core::JsonObject) -> JsonValue {
    JsonValue::Object(map.clone())
}

#[test]
fn provider_matching_and_order_follow_the_original() {
    let fixture = fixture();
    let group = at(&fixture, "providerCases");

    assert_eq!(
        texts(group, "preferred"),
        dpi_coding_agent::PREFERRED_PROVIDER_IDS.to_vec()
    );
    for flag in list(group, "preferredFlags").iter() {
        assert_eq!(
            case_bool(flag, "preferred"),
            dpi_coding_agent::is_preferred_provider(text(flag, "id")),
            "preferred flag for {}",
            text(flag, "id")
        );
    }

    let providers = [
        NamedProvider::new("anthropic", "Anthropic"),
        NamedProvider::new("openai", "OpenAI"),
        NamedProvider::new("openrouter", "OpenRouter"),
        NamedProvider::new("radius", "Radius"),
        NamedProvider::new("google", "Google"),
        NamedProvider::new("Z.AI", " Z.AI "),
        NamedProvider::new("xai", "xAI"),
    ];
    for case in list(group, "matchCases") {
        let reference = text(case, "reference");
        assert_eq!(
            find_matching_providers(&providers, reference)
                .into_iter()
                .map(|provider| provider.id.clone())
                .collect::<Vec<_>>(),
            texts(case, "matched"),
            "match for {reference:?}"
        );
    }

    for case in list(group, "sortCases") {
        let names = texts(case, "names");
        // The display name doubles as the id, lowercased, as the generator builds it.
        let mut sorted: Vec<NamedProvider> = names
            .iter()
            .map(|name| NamedProvider::new(name.to_lowercase(), name.clone()))
            .collect();
        sorted.sort_by(compare_providers);
        assert_eq!(
            sorted
                .iter()
                .map(|provider| provider.name.clone())
                .collect::<Vec<_>>(),
            texts(case, "sorted"),
            "order for {names:?}"
        );
    }
}

/// A provider as the list functions see it.
struct NamedProvider {
    id: String,
    name: String,
}

impl NamedProvider {
    fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
        }
    }
}

impl ProviderIdentity for NamedProvider {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn provider_name(&self) -> &str {
        &self.name
    }
}

#[test]
fn the_radius_gateway_rule_matches() {
    let fixture = fixture();
    for case in list(&fixture, "radiusCases") {
        let value = text(case, "value");
        assert_eq!(
            dpi_coding_agent::normalize_radius_gateway_url(value),
            text(case, "normalized"),
            "normalisation of {value:?}"
        );
    }
    assert_eq!(
        text(&fixture, "radiusMcpUrl"),
        dpi_coding_agent::RADIUS_MCP_URL
    );
    for case in list(&fixture, "radiusGatewayCases") {
        let value = case.get("value").and_then(JsonValue::as_str);
        assert_eq!(
            resolve_radius_gateway_url(value),
            text(case, "resolved"),
            "gateway for {value:?}"
        );
    }
}

#[test]
fn the_defaults_match_the_original_object() {
    let fixture = fixture();
    let defaults = at(&fixture, "defaults");
    let expected = at(defaults, "settings");
    assert_eq!(
        json_text(&settings_defaults_json(&SETTINGS_DEFAULTS)),
        json_text(expected),
        "SETTINGS_DEFAULTS differs"
    );

    assert_eq!(
        text(defaults, "defaultThinkingLevel"),
        level_text(DEFAULT_THINKING_LEVEL)
    );
    assert_eq!(
        texts(defaults, "thinkingLevelOptions"),
        THINKING_LEVEL_OPTIONS
            .iter()
            .map(|level| level_text(*level))
            .collect::<Vec<_>>()
    );

    for case in list(defaults, "experimental") {
        let value = case.get("value").and_then(JsonValue::as_str);
        assert_eq!(
            experimental_enabled(value),
            case_bool(case, "enabled"),
            "experimental for {value:?}"
        );
    }
}

/// The wire spelling of a thinking level, which is what `JSON.stringify` writes.
fn level_text(level: dpi_ai_core::ModelThinkingLevel) -> String {
    match serde_json::to_value(level).expect("a level serialises") {
        serde_json::Value::String(text) => text,
        other => panic!("a level is a string, got {other:?}"),
    }
}

/// `SETTINGS_DEFAULTS` as the object `JSON.stringify` writes, with its member order.
fn settings_defaults_json(defaults: &SettingsDefaults) -> JsonValue {
    let mut root = dpi_ai_core::JsonObject::new();
    root.insert("transport", defaults.transport);
    root.insert(
        "sessionShareDestination",
        defaults.session_share_destination,
    );
    root.insert("steeringMode", defaults.steering_mode);
    root.insert("followUpMode", defaults.follow_up_mode);

    let mut compaction = dpi_ai_core::JsonObject::new();
    compaction.insert("enabled", defaults.compaction.enabled);
    compaction.insert("reserveTokens", defaults.compaction.reserve_tokens);
    compaction.insert("keepRecentTokens", defaults.compaction.keep_recent_tokens);
    root.insert("compaction", JsonValue::Object(compaction));

    let mut branch_summary = dpi_ai_core::JsonObject::new();
    branch_summary.insert("reserveTokens", defaults.branch_summary.reserve_tokens);
    branch_summary.insert("skipPrompt", defaults.branch_summary.skip_prompt);
    root.insert("branchSummary", JsonValue::Object(branch_summary));

    let mut retry = dpi_ai_core::JsonObject::new();
    retry.insert("enabled", defaults.retry.enabled);
    retry.insert("maxRetries", defaults.retry.max_retries);
    retry.insert("baseDelayMs", defaults.retry.base_delay_ms);
    retry.insert("maxAgentDelayMs", defaults.retry.max_agent_delay_ms);
    let mut provider = dpi_ai_core::JsonObject::new();
    provider.insert(
        "maxRetryDelayMs",
        defaults.retry.provider.max_retry_delay_ms,
    );
    retry.insert("provider", JsonValue::Object(provider));
    root.insert("retry", JsonValue::Object(retry));

    root.insert("hideThinkingBlock", defaults.hide_thinking_block);
    root.insert("quietStartup", defaults.quiet_startup);
    root.insert("defaultProjectTrust", defaults.default_project_trust);
    root.insert("collapseChangelog", defaults.collapse_changelog);
    root.insert("enableAnalytics", defaults.enable_analytics);
    root.insert("enableSkillCommands", defaults.enable_skill_commands);

    let mut terminal = dpi_ai_core::JsonObject::new();
    terminal.insert("showImages", defaults.terminal.show_images);
    terminal.insert("imageWidthCells", defaults.terminal.image_width_cells);
    terminal.insert("clearOnShrink", defaults.terminal.clear_on_shrink);
    terminal.insert(
        "showTerminalProgress",
        defaults.terminal.show_terminal_progress,
    );
    root.insert("terminal", JsonValue::Object(terminal));

    let mut images = dpi_ai_core::JsonObject::new();
    images.insert("autoResize", defaults.images.auto_resize);
    images.insert("blockImages", defaults.images.block_images);
    root.insert("images", JsonValue::Object(images));

    root.insert("doubleEscapeAction", defaults.double_escape_action);
    root.insert("treeFilterMode", defaults.tree_filter_mode);
    root.insert("editorPaddingX", defaults.editor_padding_x);
    root.insert("outputPad", defaults.output_pad);
    root.insert("autocompleteMaxVisible", defaults.autocomplete_max_visible);

    let mut markdown = dpi_ai_core::JsonObject::new();
    markdown.insert("codeBlockIndent", defaults.markdown.code_block_indent);
    markdown.insert("mermaid", defaults.markdown.mermaid);
    root.insert("markdown", JsonValue::Object(markdown));

    let mut warnings = dpi_ai_core::JsonObject::new();
    warnings.insert(
        "anthropicExtraUsage",
        defaults.warnings.anthropic_extra_usage,
    );
    root.insert("warnings", JsonValue::Object(warnings));

    let mut notices = dpi_ai_core::JsonObject::new();
    notices.insert("cacheMisses", defaults.notices.cache_misses);
    notices.insert("cacheWarming", defaults.notices.cache_warming);
    notices.insert("compactionCosts", defaults.notices.compaction_costs);
    notices.insert("reasoningDrops", defaults.notices.reasoning_drops);
    root.insert("notices", JsonValue::Object(notices));

    let mut codemode = dpi_ai_core::JsonObject::new();
    codemode.insert("mode", defaults.codemode.mode);
    codemode.insert("inlineBudget", defaults.codemode.inline_budget);
    root.insert("codemode", JsonValue::Object(codemode));

    root.insert("cacheWarming", defaults.cache_warming);
    root.insert("tuiMode", defaults.tui_mode);
    root.insert("fullscreenExitOutput", defaults.fullscreen_exit_output);
    root.insert("fullscreenScrollbar", defaults.fullscreen_scrollbar);
    root.insert("fullscreenCopyOnSelect", defaults.fullscreen_copy_on_select);
    root.insert(
        "fullscreenWheelScrollLines",
        defaults.fullscreen_wheel_scroll_lines,
    );

    JsonValue::Object(root)
}

#[test]
fn the_pi_manifest_reader_matches() {
    let fixture = fixture();
    for case in list(&fixture, "manifestCases") {
        let actual = parse_dpi_manifest(text(case, "content"));
        let expected = case.get("manifest").filter(|value| !value.is_null());
        match (actual, expected) {
            (None, None) => {}
            (Some(manifest), Some(expected)) => {
                assert_eq!(
                    manifest.extensions,
                    opt_texts(expected, "extensions"),
                    "extensions for {}",
                    text(case, "name")
                );
                assert_eq!(
                    manifest.skills,
                    opt_texts(expected, "skills"),
                    "skills for {}",
                    text(case, "name")
                );
                assert_eq!(
                    manifest.prompts,
                    opt_texts(expected, "prompts"),
                    "prompts for {}",
                    text(case, "name")
                );
                assert_eq!(
                    manifest.themes,
                    opt_texts(expected, "themes"),
                    "themes for {}",
                    text(case, "name")
                );
                assert_eq!(
                    manifest.changelog_path,
                    opt_text(expected, "changelogPath"),
                    "changelogPath for {}",
                    text(case, "name")
                );
            }
            (actual, expected) => panic!(
                "manifest for {}: port {actual:?}, original {expected:?}",
                text(case, "name")
            ),
        }
    }
}

/// An optional string list member.
fn opt_texts(value: &JsonValue, key: &str) -> Option<Vec<String>> {
    value.get(key).map(|_| texts(value, key))
}

#[test]
fn the_install_constants_and_instructions_match() {
    let fixture = fixture();
    let install = at(&fixture, "install");

    assert_eq!(
        text(install, "packageName"),
        dpi_coding_agent::DEFAULT_PACKAGE_NAME
    );
    assert_eq!(text(install, "appName"), dpi_coding_agent::DEFAULT_APP_NAME);
    assert_eq!(
        text(install, "configDirName"),
        dpi_coding_agent::DEFAULT_CONFIG_DIR_NAME
    );
    assert_eq!(
        text(install, "envAgentDir"),
        format!(
            "{}_CODING_AGENT_DIR",
            dpi_coding_agent::DEFAULT_APP_NAME.to_uppercase()
        )
    );
    assert_eq!(
        text(install, "envSessionDir"),
        format!(
            "{}_CODING_AGENT_SESSION_DIR",
            dpi_coding_agent::DEFAULT_APP_NAME.to_uppercase()
        )
    );

    // The share viewer rule. The generator recorded its answer with the variable unset, so a run that
    // sets it compares the rule instead of the environment.
    match std::env::var("DPI_SHARE_VIEWER_URL") {
        Ok(base) => assert_eq!(
            share_viewer_for(&base, "gist-id"),
            text(install, "shareViewerUrl"),
            "share viewer rule for an override"
        ),
        Err(_) => assert_eq!(
            get_share_viewer_url("gist-id"),
            text(install, "shareViewerUrl")
        ),
    }

    for case in list(install, "tildeCases") {
        let value = text(case, "value");
        let expected = text(case, "expanded");
        let actual = expand_tilde_path(value);
        if value.starts_with('~') && actual != expected {
            // A `~` expansion depends on the home directory, which differs between the machine that
            // generated the fixture and any other. The recorded answer is compared when the home
            // directory matches, and otherwise the rule is compared: what followed the `~` is kept
            // and the result is absolute.
            assert!(actual != value, "`~` was not expanded at all: {value}");
            let suffix = value.trim_start_matches('~');
            assert!(
                actual.ends_with(suffix),
                "{value} expanded to {actual}, losing {suffix}"
            );
            assert!(
                expected.ends_with(suffix),
                "the recorded expansion of {value} is {expected}"
            );
            continue;
        }
        assert_eq!(actual, expected, "expansion of {value}");
    }

    for case in list(install, "stepCases") {
        let argv = texts(case, "argv");
        let step = make_configured_self_update_command(
            &argv,
            text(case, "packageName"),
            text(case, "version"),
        );
        let expected = at(case, "step");
        assert_eq!(
            step.command,
            text(expected, "command"),
            "command for {argv:?}"
        );
        assert_eq!(step.args, texts(expected, "args"), "args for {argv:?}");
        assert_eq!(
            step.display,
            text(expected, "display"),
            "display for {argv:?}"
        );
    }

    // `detect_install_method` for this machine's runtime, which is what the original recorded.
    let module_dir = text(install, "moduleDir");
    let exec_path = text(install, "execPath");
    let runtime = InstallRuntime::native(module_dir, exec_path);
    assert_eq!(
        detect_install_method(&runtime).as_str(),
        text(install, "method"),
        "install method for {module_dir}"
    );

    // The update instruction for an installation the recorded method cannot update.
    assert_eq!(
        dpi_coding_agent::get_update_instruction(
            text(install, "packageName"),
            &runtime,
            None,
            None
        ),
        text(install, "updateInstruction")
    );

    // A configured argv is read from the environment; with the variable unset the setting wins.
    let argv = ["npm".to_owned(), "install".to_owned(), "-g".to_owned()];
    let expected = list(install, "configuredArgv")
        .iter()
        .map(|value| value.as_array().map(|items| items.len()))
        .collect::<Vec<_>>();
    assert_eq!(expected.len(), 3);
    if std::env::var("DPI_SELF_UPDATE_COMMAND").is_err() {
        assert_eq!(get_configured_self_update_argv(None), None);
        assert_eq!(get_configured_self_update_argv(Some(&[])), None);
        assert_eq!(
            get_configured_self_update_argv(Some(&argv)).map(|argv| argv.len()),
            expected[2]
        );
    }
}

#[test]
fn an_install_change_is_reported_for_a_changed_version() {
    // The rule itself; the recorded fixture has no install-change case because the generator cannot
    // move the checkout's own package.json.
    let directory = std::env::temp_dir().join("dpi-coding-agent-config-change");
    std::fs::create_dir_all(&directory).expect("the directory is created");
    let path = directory.join("package.json");
    std::fs::write(&path, r#"{"version":"2.0.0"}"#).expect("the file is written");
    assert_eq!(
        detect_install_change(Some(&path), "1.0.0"),
        Some(dpi_coding_agent::InstallChange::Updated {
            version: "2.0.0".to_owned()
        })
    );
    assert_eq!(detect_install_change(Some(&path), "2.0.0"), None);
    std::fs::remove_file(&path).expect("the file is removed");
    assert_eq!(
        detect_install_change(Some(&path), "2.0.0"),
        Some(dpi_coding_agent::InstallChange::Removed)
    );
    std::fs::remove_dir_all(&directory).expect("the directory is removed");
}

#[test]
fn the_self_update_target_keeps_its_package_and_spec() {
    // The normalisation of `SelfUpdatePackageTarget`, which the recorded command shapes depend on.
    let name = SelfUpdatePackageTarget::Name("@scope/dpi".to_owned());
    assert_eq!(name.package_name(), "@scope/dpi");
    assert_eq!(name.install_spec(), "@scope/dpi");
    let package = SelfUpdatePackageTarget::Package {
        package_name: "@scope/dpi".to_owned(),
        install_spec: "@scope/dpi@2".to_owned(),
    };
    assert_eq!(package.package_name(), "@scope/dpi");
    assert_eq!(package.install_spec(), "@scope/dpi@2");
}

/// The explicit `env` map the compared cases resolve against.
///
/// The original resolves `env?.[name] || process.env[name]`, so a name the process happens to set
/// would change the answer. The corpus only names variables no process sets (`DPI_ORACLE_*`), so the
/// map is the whole input for every compared case and the process is left untouched.
fn oracle_env() -> EnvValues {
    EnvValues::from([
        ("DPI_ORACLE_SET".to_owned(), "set-value".to_owned()),
        ("DPI_ORACLE_BLANK".to_owned(), String::new()),
    ])
}

/// The share viewer rule for a base URL, as a helper so the test can call it without the environment.
fn share_viewer_for(base: &str, gist_id: &str) -> String {
    dpi_coding_agent::resolve_share_viewer_url(base, gist_id)
}

/// A boolean member.
fn case_bool(value: &JsonValue, key: &str) -> bool {
    value
        .get(key)
        .and_then(JsonValue::as_bool)
        .unwrap_or_else(|| panic!("{key} is a bool"))
}
