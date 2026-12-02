// The resource loader against the oracle: `core/resource-loader.ts` run over a temporary agent and
// project directory, recorded by `tools/suites/coding_agent_resource_loader.mjs`.
//
// The fixture holds the tree (so this test cannot disagree with the suite about its inputs) and, for
// seven loaders, every answer the loader gave: the extension set with its source info and its
// errors and warnings, the skills, prompts and themes with the diagnostics each produced, the context
// files, and the resolved system prompt. It also records the two context-file walks (a plain ancestor
// chain and a linked worktree whose copy shadows the main repository's) and the install-warning text
// for all three scopes.
//
// Two hosts differences the test states rather than hides:
//
//   * **The root is under `/tmp`.** The loader discovers `<home>/.agents/skills` and every
//     `.agents/skills` of the working directory's ancestors, so a working directory under the real
//     home would add this machine's own skills to every list. The fixture asserts that nothing it
//     recorded escapes the tree, which is what keeps that assumption honest.
//   * **`HOME` is the tree's own `home/`.** One `#[test]` drives every case, so no other test in this
//     binary observes the temporary `HOME`.
//
// A malformed theme file's message is the one field that cannot be compared: the original reports
// `JSON.parse`'s `SyntaxError` text and this crate `serde_json`'s. That diagnostic is compared by
// severity and path, and the recorded text says why.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dpi_coding_agent::core::agent_session::extensions::CommandHandler;
use dpi_coding_agent::core::extensions::loader::ExtensionApi;
use dpi_coding_agent::core::extensions::types::{
    ExtensionFlag, ExtensionLoadWarning, FactoryFuture, InlineExtension, LoadExtensionsResult,
    LoadedExtension,
};
use dpi_coding_agent::core::package_manager::PackageInstallFailure;
use dpi_coding_agent::core::resource_loader::{
    ContextFile, DefaultResourceLoader, ProjectContextFilesOptions, ProjectTrustResolver,
    ResourceExtensionPath, ResourceExtensionPaths, ResourceLoaderOptions,
    ResourceLoaderReloadOptions, format_package_install_warning, is_builtin_extension,
    load_project_context_files,
};
use dpi_coding_agent::core::source_info::{SourceInfo, SourceScope};
use dpi_coding_agent::diagnostics::{DiagnosticLevel, ResourceDiagnostic};
use dpi_coding_agent::extensions::reply::ExtensionHost;
use dpi_coding_agent::extensions::tool_definition::ToolDefinition;
use dpi_coding_agent::modes::interactive::theme::theme::set_terminal_colors;
use dpi_coding_agent::typebox::Schema;
use dpi_tui::terminal_colors::{RgbColor, TerminalColors};
use serde_json::{Map, Value, json};

const FIXTURE: &str = include_str!("fixtures/coding_agent_resource_loader.json");

/// The colour pair the suite states before it records any theme, so a token left at `""` resolves to
/// a recorded value instead of to the detecting host's.
fn terminal_colors() -> TerminalColors {
    TerminalColors {
        foreground: Some(RgbColor {
            r: 192.0,
            g: 192.0,
            b: 192.0,
        }),
        background: Some(RgbColor {
            r: 16.0,
            g: 16.0,
            b: 16.0,
        }),
        palette: None,
    }
}

/// `ROOT/` in the fixture is the test's own temporary root.
fn expand(root: &str, text: &str) -> String {
    text.replace("ROOT/", &format!("{root}/"))
}

/// The reverse: a path from this run, as the fixture spells it.
fn substitute(root: &str, value: &mut Value) {
    match value {
        Value::String(text) => *text = text.replace(root, "ROOT"),
        Value::Array(entries) => entries.iter_mut().for_each(|entry| substitute(root, entry)),
        Value::Object(entries) => entries
            .values_mut()
            .for_each(|entry| substitute(root, entry)),
        _ => {}
    }
}

fn write_tree(root: &str, tree: &Value) {
    let files = tree.as_object().expect("the fixture's tree is an object");
    for (path, text) in files {
        // The tree's keys are relative to the fixture root; only the file bodies use `ROOT/`.
        let full = PathBuf::from(root).join(path);
        let text = text.as_str().expect("every tree entry is text");
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create the tree's directories");
        }
        std::fs::write(&full, expand(root, text)).expect("write the tree's files");
    }
}

fn temp_root() -> String {
    let base = if Path::new("/tmp").exists() {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_nanos();
    let root = base.join(format!(
        "dpi-resource-loader-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).expect("create the root");
    std::fs::canonicalize(&root)
        .expect("canonicalize the root")
        .to_string_lossy()
        .into_owned()
}

/// `std::env::set_var` is `unsafe` in Rust 2024 because another thread could read the environment at
/// the same time. This binary's only environment reader is the case below, which runs on one thread.
fn unsafe_env_set(key: &str, value: &str) {
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var(key, value);
    }
}

fn unsafe_env_remove(key: &str) {
    #[allow(unsafe_code)]
    unsafe {
        std::env::remove_var(key);
    }
}

// ============================================================================
// Projections: the same shape the suite recorded
// ============================================================================

fn source_info_json(info: Option<&SourceInfo>) -> Value {
    match info {
        None => Value::Null,
        Some(info) => {
            let mut object = Map::new();
            object.insert("path".to_owned(), json!(info.path));
            object.insert("source".to_owned(), json!(info.source));
            object.insert("scope".to_owned(), json!(info.scope.as_str()));
            object.insert("origin".to_owned(), json!(info.origin.as_str()));
            object.insert(
                "baseDir".to_owned(),
                info.base_dir.clone().map_or(Value::Null, Value::String),
            );
            object.insert(
                "changelogPath".to_owned(),
                info.changelog_path
                    .clone()
                    .map_or(Value::Null, Value::String),
            );
            Value::Object(object)
        }
    }
}

fn diagnostic_json(diagnostic: &ResourceDiagnostic) -> Value {
    let level = match diagnostic.level {
        DiagnosticLevel::Warning => "warning",
        DiagnosticLevel::Error => "error",
        DiagnosticLevel::Collision => "collision",
    };
    let collision = match &diagnostic.collision {
        None => Value::Null,
        Some(collision) => json!({
            "resourceType": collision.resource_type.as_str(),
            "name": collision.name,
            "winnerPath": collision.winner_path,
            "loserPath": collision.loser_path,
        }),
    };
    json!({
        "type": level,
        "message": diagnostic.message,
        "path": diagnostic.path,
        "collision": collision,
    })
}

fn diagnostics_json(diagnostics: &[ResourceDiagnostic]) -> Value {
    let mut entries: Vec<Value> = diagnostics.iter().map(diagnostic_json).collect();
    entries.sort_by(|left, right| {
        let key = |value: &Value| {
            format!(
                "{}\u{0}{}\u{0}{}",
                value["type"].as_str().unwrap_or_default(),
                value["message"].as_str().unwrap_or_default(),
                value["path"].as_str().unwrap_or_default(),
            )
        };
        key(left).cmp(&key(right))
    });
    Value::Array(entries)
}

fn string_array(values: &[String]) -> Value {
    Value::Array(values.iter().map(|value| json!(value)).collect())
}

fn extension_json(extension: &LoadedExtension) -> Value {
    let mut commands: Vec<Value> = extension
        .commands
        .iter()
        .map(|command| {
            json!({
                "name": command.name,
                "description": if command.description.is_empty() {
                    Value::Null
                } else {
                    json!(command.description)
                },
                // `command.sourceInfo` is the registering extension's, which the original records here.
                "sourceInfo": source_info_json(Some(&command.source_info)),
            })
        })
        .collect();
    commands.sort_by_key(|entry| entry["name"].as_str().unwrap_or_default().to_owned());

    let mut flags: Vec<Value> = extension
        .flags
        .iter()
        .map(|flag| {
            json!({
                "name": flag.name(),
                "type": flag.kind(),
                "default": match flag.default_value() {
                    None => Value::Null,
                    Some(value) => serde_json::from_str(&value.to_json().to_json_text())
                        .expect("a flag value is JSON"),
                },
                "extensionPath": flag.extension_path(),
            })
        })
        .collect();
    flags.sort_by_key(|entry| entry["name"].as_str().unwrap_or_default().to_owned());

    json!({
        "path": extension.path,
        "resolvedPath": extension.resolved_path,
        "hidden": extension.hidden,
        "replaceable": extension.replaceable,
        "sourceInfo": source_info_json(Some(&extension.source_info)),
        "tools": string_array(&extension.tools),
        "commands": commands,
        "flags": flags,
        "shortcuts": Value::Array(extension.shortcuts.iter().map(|shortcut| json!(shortcut.shortcut.as_str())).collect()),
        "handlerTags": string_array(&extension.handler_tags),
    })
}

fn extensions_json(result: &LoadExtensionsResult) -> Value {
    let mut extensions: Vec<Value> = result.extensions.iter().map(extension_json).collect();
    extensions.sort_by_key(|entry| entry["path"].as_str().unwrap_or_default().to_owned());

    let mut errors: Vec<Value> = result
        .errors
        .iter()
        .map(|error| json!({ "path": error.path, "error": error.error }))
        .collect();
    errors.sort_by_key(|entry| entry["path"].as_str().unwrap_or_default().to_owned());

    let mut warnings: Vec<Value> = result
        .warnings
        .iter()
        .map(|warning| json!({ "path": warning.path, "warning": warning.warning }))
        .collect();
    warnings.sort_by_key(|entry| {
        format!(
            "{}\u{0}{}",
            entry["path"].as_str().unwrap_or_default(),
            entry["warning"].as_str().unwrap_or_default()
        )
    });

    let mut flag_values: Vec<Value> = result
        .runtime
        .flag_values()
        .into_iter()
        .map(|(name, value)| {
            json!({
                "name": name,
                "value": serde_json::from_str::<Value>(&value.to_json().to_json_text())
                    .expect("a flag value is JSON"),
            })
        })
        .collect();
    flag_values.sort_by_key(|entry| entry["name"].as_str().unwrap_or_default().to_owned());

    json!({
        "extensions": extensions,
        "errors": errors,
        "warnings": warnings,
        "flagValues": flag_values,
    })
}

fn skills_json(loader: &DefaultResourceLoader) -> Value {
    let mut skills: Vec<Value> = loader
        .skills()
        .iter()
        .map(|skill| {
            json!({
                "name": skill.name,
                "description": skill.description,
                "filePath": skill.file_path,
                "baseDir": skill.base_dir,
                "disableModelInvocation": skill.disable_model_invocation,
                "sourceInfo": source_info_json(Some(&skill.source_info)),
            })
        })
        .collect();
    skills.sort_by_key(|entry| {
        format!(
            "{}\u{0}{}",
            entry["name"].as_str().unwrap_or_default(),
            entry["filePath"].as_str().unwrap_or_default()
        )
    });
    json!({
        "skills": skills,
        "diagnostics": diagnostics_json(loader.skill_diagnostics()),
    })
}

fn prompts_json(loader: &DefaultResourceLoader) -> Value {
    let mut prompts: Vec<Value> = loader
        .prompts()
        .iter()
        .map(|prompt| {
            json!({
                "name": prompt.name,
                "description": prompt.description,
                "argumentHint": prompt.argument_hint,
                "content": prompt.content,
                "filePath": prompt.file_path,
                "sourceInfo": source_info_json(Some(&prompt.source_info)),
            })
        })
        .collect();
    prompts.sort_by_key(|entry| {
        format!(
            "{}\u{0}{}",
            entry["name"].as_str().unwrap_or_default(),
            entry["filePath"].as_str().unwrap_or_default()
        )
    });
    json!({
        "prompts": prompts,
        "diagnostics": diagnostics_json(loader.prompt_diagnostics()),
    })
}

fn themes_json(loader: &DefaultResourceLoader) -> Value {
    let terminal = terminal_colors();
    let mut themes: Vec<Value> = loader
        .themes()
        .iter()
        .map(|theme| {
            let colors: BTreeMap<String, String> = theme
                .colors(&terminal)
                .into_iter()
                .map(|(token, color)| (token, dpi_tui::colors::color_to_hex(color)))
                .collect();
            json!({
                "name": theme.name(),
                "sourcePath": theme.source_path(),
                "appearance": match theme.appearance() {
                    Some(dpi_coding_agent::modes::interactive::theme::theme::ThemeAppearance::Dark) => "dark",
                    Some(dpi_coding_agent::modes::interactive::theme::theme::ThemeAppearance::Light) => "light",
                    None => "",
                },
                "sourceInfo": source_info_json(loader.theme_source_info(theme)),
                "colors": colors,
            })
        })
        .collect();
    themes.sort_by_key(|entry| {
        format!(
            "{}\u{0}{}",
            entry["name"].as_str().unwrap_or_default(),
            entry["sourcePath"].as_str().unwrap_or_default()
        )
    });
    json!({
        "themes": themes,
        "diagnostics": diagnostics_json(loader.theme_diagnostics()),
    })
}

fn agents_files_json(files: &[ContextFile]) -> Value {
    json!({
        "agentsFiles": files
            .iter()
            .map(|file| json!({ "path": file.path, "content": file.content }))
            .collect::<Vec<Value>>(),
    })
}

fn loader_json(loader: &DefaultResourceLoader) -> Value {
    json!({
        "extensions": extensions_json(loader.extensions()),
        "skills": skills_json(loader),
        "prompts": prompts_json(loader),
        "themes": themes_json(loader),
        "agentsFiles": agents_files_json(loader.agents_files()),
        "systemPrompt": {
            "content": loader.system_prompt(),
            "source": loader.system_prompt_source().map(|path| json!({ "path": path })),
        },
        "appendSystemPrompt": {
            "lines": string_array(loader.append_system_prompt()),
            "sources": loader
                .append_system_prompt_sources()
                .iter()
                .map(|path| json!({ "path": path }))
                .collect::<Vec<Value>>(),
        },
    })
}

// ============================================================================
// The scenarios
// ============================================================================

type Factory = Arc<dyn for<'a> Fn(&'a ExtensionApi) -> FactoryFuture<'a> + Send + Sync>;

fn factory(body: impl Fn(&ExtensionApi) + Send + Sync + 'static) -> Factory {
    Arc::new(move |api: &ExtensionApi| {
        body(api);
        Box::pin(async { Ok(()) })
    })
}

fn noop_command() -> CommandHandler {
    Arc::new(|_args: String, _host: &dyn ExtensionHost| Box::pin(async { Ok(()) }))
}

fn tool_factory(name: &'static str) -> Factory {
    factory(move |api| {
        let _ = api.register_tool(&ToolDefinition::new(
            name,
            format!("The {name} tool"),
            Schema::object(Vec::new()),
        ));
    })
}

fn command_factory(name: &'static str, description: &'static str) -> Factory {
    factory(move |api| {
        let _ = api.register_command(name, Some(description), noop_command());
    })
}

fn bool_flag_factory(name: &'static str) -> Factory {
    factory(move |api| {
        let _ = api.register_flag(ExtensionFlag::Boolean {
            name: name.to_owned(),
            description: None,
            default: None,
            extension_path: api.path().to_owned(),
        });
    })
}

fn throwing_factory() -> Factory {
    Arc::new(|_: &ExtensionApi| Box::pin(async { Err("fixture factory refused".to_owned()) }))
}

fn named(name: &str, factory: Factory) -> InlineExtension {
    InlineExtension::Named {
        name: name.to_owned(),
        factory,
        hidden: false,
        replaceable: false,
        builtin: false,
    }
}

fn named_hidden(name: &str, factory: Factory) -> InlineExtension {
    InlineExtension::Named {
        name: name.to_owned(),
        factory,
        hidden: true,
        replaceable: false,
        builtin: false,
    }
}

fn builtin(name: &str, replaceable: bool) -> InlineExtension {
    InlineExtension::Named {
        name: name.to_owned(),
        factory: factory(|api| {
            if api.path() == "builtin:second" {
                let _ = api.register_flag(ExtensionFlag::String {
                    name: "second-flag".to_owned(),
                    description: None,
                    default: Some("on".to_owned()),
                    extension_path: api.path().to_owned(),
                });
                return;
            }
            let _ = api.register_command("mcp", Some("Built-in MCP"), noop_command());
            let _ = api.register_tool(&ToolDefinition::new(
                "builtin-tool",
                "Registered by the built-in extension",
                Schema::object(Vec::new()),
            ));
        }),
        hidden: true,
        replaceable,
        builtin: true,
    }
}

/// The factory list every loader in the fixture is built with, in the suite's order.
fn shared_factories() -> Vec<InlineExtension> {
    vec![
        builtin("demo", true),
        builtin("second", false),
        named_hidden("hidden-extension", tool_factory("hidden-tool")),
        InlineExtension::Factory(throwing_factory()),
        InlineExtension::Factory(tool_factory("shared")),
        InlineExtension::Factory(tool_factory("shared")),
        named(
            "mcp-extension",
            command_factory("mcp", "A third-party MCP command"),
        ),
        named("flag-extension", bool_flag_factory("second-flag")),
    ]
}

/// A trust resolver that always answers "no", which is the case the fixture records.
struct Untrusted;

#[async_trait::async_trait]
impl ProjectTrustResolver for Untrusted {
    async fn resolve_project_trust(&self, _extensions_result: &LoadExtensionsResult) -> bool {
        false
    }
}

fn metadata(source: &str) -> dpi_coding_agent::core::package_manager::PathMetadata {
    dpi_coding_agent::core::package_manager::PathMetadata {
        source: source.to_owned(),
        scope: SourceScope::Temporary,
        origin: dpi_coding_agent::core::source_info::SourceOrigin::TopLevel,
        base_dir: None,
        changelog_path: None,
        package_root: None,
    }
}

/// The first place two JSON values disagree, as a path, or `None` when they agree.
fn first_difference(expected: &Value, actual: &Value, path: &str) -> Option<String> {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            let mut keys: Vec<&String> = expected.keys().chain(actual.keys()).collect();
            keys.sort_unstable();
            keys.dedup();
            for key in keys {
                let location = format!("{path}.{key}");
                match (expected.get(key), actual.get(key)) {
                    (Some(expected), Some(actual)) => {
                        if let Some(difference) = first_difference(expected, actual, &location) {
                            return Some(difference);
                        }
                    }
                    (expected, actual) => {
                        return Some(format!(
                            "{location}: expected {}, got {}",
                            expected.map_or("<absent>", |_| "a value"),
                            actual.map_or("<absent>", |_| "a value")
                        ));
                    }
                }
            }
            None
        }
        (Value::Array(expected), Value::Array(actual)) => {
            if expected.len() != actual.len() {
                return Some(format!(
                    "{path}: expected {} entries, got {}: {expected:?} vs {actual:?}",
                    expected.len(),
                    actual.len()
                ));
            }
            for (index, (expected, actual)) in expected.iter().zip(actual.iter()).enumerate() {
                if let Some(difference) =
                    first_difference(expected, actual, &format!("{path}[{index}]"))
                {
                    return Some(difference);
                }
            }
            None
        }
        (expected, actual) if expected == actual => None,
        (expected, actual) => Some(format!("{path}: expected {expected}, got {actual}")),
    }
}

fn assert_matches(expected: &Value, actual: &Value, label: &str) {
    if let Some(difference) = first_difference(expected, actual, label) {
        panic!("{difference}");
    }
}

/// The malformed theme's message is the one field two JSON parsers cannot agree on, so both sides are
/// rewritten to the same marker: the diagnostic's severity, path and position in the list are still
/// compared, and the recorded text is what the original produced.
fn normalize_parser_messages(value: &mut Value) {
    match value {
        Value::String(text) => {
            if text.starts_with("Failed to parse theme ") {
                *text = "Failed to parse theme <parser message>".to_owned();
            }
        }
        Value::Array(entries) => entries.iter_mut().for_each(normalize_parser_messages),
        Value::Object(entries) => entries.values_mut().for_each(normalize_parser_messages),
        _ => {}
    }
}

async fn run_scenarios(root: &str) -> Value {
    let cwd = format!("{root}/project");
    let agent_dir = format!("{root}/agent");

    // The plain scenario: everything is on and the paths a CLI passed are added on top of discovery.
    let mut plain_loader = DefaultResourceLoader::new(ResourceLoaderOptions {
        additional_extension_paths: vec![
            format!("{root}/missing/extension.js"),
            "builtin:ghost".to_owned(),
        ],
        additional_skill_paths: vec![
            format!("{root}/extra/extra-skill"),
            format!("{root}/missing/skill"),
        ],
        additional_prompt_template_paths: vec![
            format!("{root}/extra/extra-prompt.md"),
            format!("{root}/missing/prompt.md"),
        ],
        additional_theme_paths: vec![
            format!("{root}/extra/extra-theme.json"),
            format!("{root}/project/themes-not-json"),
            format!("{root}/extra/not-a.json"),
            format!("{root}/missing/theme.json"),
        ],
        extension_factories: shared_factories(),
        ..ResourceLoaderOptions::new(&cwd, &agent_dir)
    });
    plain_loader
        .reload(&ResourceLoaderReloadOptions::default())
        .await
        .expect("the settings files load");
    let plain = loader_json(&plain_loader);

    // `extendResources` after a reload: the merged path list is what the next update reads, so a path
    // added twice appears once and the extension's source info wins over the default.
    let extension_path = |path: String| ResourceExtensionPath {
        path,
        metadata: metadata("sdk"),
    };
    plain_loader.extend_resources(&ResourceExtensionPaths {
        skill_paths: vec![
            extension_path(format!("{root}/extra/extra-skill")),
            extension_path(format!("{root}/extra/extra-skill")),
            extension_path(format!("{root}/extra/extra-prompt.md")),
        ],
        prompt_paths: vec![extension_path(format!("{root}/extra/extra-prompt.md"))],
        theme_paths: vec![ResourceExtensionPath {
            path: format!("{root}/extra/extra-theme.json"),
            metadata: dpi_coding_agent::core::package_manager::PathMetadata {
                base_dir: Some("extra".to_owned()),
                ..metadata("sdk")
            },
        }],
    });
    let extended = json!({
        "skills": skills_json(&plain_loader),
        "prompts": prompts_json(&plain_loader),
        "themes": themes_json(&plain_loader),
    });

    // A reload after a file changed: the extension cache is cleared and the prompt body re-read.
    std::fs::create_dir_all(format!("{root}/project/.dpi/skills/added"))
        .expect("create the skill dir");
    // The prompts directory is the first reload's to discover; a rewrite has to be able to create it
    // in a tree that did not have one.
    std::fs::create_dir_all(format!("{root}/project/.dpi/prompts"))
        .expect("create the prompts dir");
    std::fs::write(
        format!("{root}/project/.dpi/prompts/review.md"),
        "---\ndescription: Project review, edited\n---\n\nBody of the prompt.\n",
    )
    .expect("rewrite the prompt");
    std::fs::write(
        format!("{root}/project/.dpi/skills/added/SKILL.md"),
        "---\nname: added\ndescription: Written after the first reload\n---\n\n# added\n",
    )
    .expect("write the added skill");
    plain_loader
        .reload(&ResourceLoaderReloadOptions::default())
        .await
        .expect("the second reload succeeds");
    let reloaded = json!({
        "skills": skills_json(&plain_loader),
        "prompts": prompts_json(&plain_loader),
    });

    // The untrusted scenario: the same tree, with the project untrusted.
    let mut untrusted_loader = DefaultResourceLoader::new(ResourceLoaderOptions {
        extension_factories: shared_factories(),
        ..ResourceLoaderOptions::new(&cwd, &agent_dir)
    });
    untrusted_loader
        .reload(&ResourceLoaderReloadOptions {
            resolve_project_trust: Some(&Untrusted),
        })
        .await
        .expect("the untrusted reload succeeds");
    let untrusted = loader_json(&untrusted_loader);

    // The settings' own subtractions: one `-` entry per resource type and one for a built-in.
    let disabled_cwd = format!("{root}/project-disabled");
    let mut settings_disabled_loader = DefaultResourceLoader::new(ResourceLoaderOptions {
        additional_skill_paths: vec![format!("{root}/extra/extra-skill")],
        additional_prompt_template_paths: vec![format!("{root}/extra/extra-prompt.md")],
        additional_theme_paths: vec![format!("{root}/extra/extra-theme.json")],
        extension_factories: shared_factories(),
        ..ResourceLoaderOptions::new(&disabled_cwd, &agent_dir)
    });
    settings_disabled_loader
        .reload(&ResourceLoaderReloadOptions::default())
        .await
        .expect("the settings reload succeeds");
    let settings_disabled = loader_json(&settings_disabled_loader);

    // The API flags: `disabledBuiltinExtensions` removes a built-in by name, and the `no*` flags stop a
    // resource type without stopping the paths a CLI passed.
    let mut flag_loader = DefaultResourceLoader::new(ResourceLoaderOptions {
        additional_skill_paths: vec![format!("{root}/extra/extra-skill")],
        additional_prompt_template_paths: vec![format!("{root}/extra/extra-prompt.md")],
        additional_theme_paths: vec![format!("{root}/extra/extra-theme.json")],
        extension_factories: shared_factories(),
        disabled_builtin_extensions: vec!["second".to_owned()],
        no_skills: true,
        no_prompt_templates: true,
        no_themes: true,
        no_context_files: true,
        ..ResourceLoaderOptions::new(&disabled_cwd, &agent_dir)
    });
    flag_loader
        .reload(&ResourceLoaderReloadOptions::default())
        .await
        .expect("the flags reload succeeds");
    let flags = loader_json(&flag_loader);

    // `noExtensions` keeps the CLI's own `-e` paths and drops everything the settings contributed.
    let mut no_extensions_loader = DefaultResourceLoader::new(ResourceLoaderOptions {
        no_extensions: true,
        additional_extension_paths: vec![format!("{root}/pkg/extensions/good.js")],
        ..ResourceLoaderOptions::new(&cwd, &agent_dir)
    });
    no_extensions_loader
        .reload(&ResourceLoaderReloadOptions::default())
        .await
        .expect("the no-extensions reload succeeds");
    let no_extensions = extensions_json(no_extensions_loader.extensions());

    // Every override hook, each marking the answer it was handed.
    let mut override_loader = DefaultResourceLoader::new(ResourceLoaderOptions {
        system_prompt: Some("Explicit system prompt.\n".to_owned()),
        append_system_prompt: Some(vec!["Explicit append.\n".to_owned()]),
        extensions_override: Some(Box::new(|mut base: LoadExtensionsResult| {
            base.warnings.push(ExtensionLoadWarning {
                path: "<overridden>".to_owned(),
                warning: "extensions override ran".to_owned(),
            });
            base
        })),
        skills_override: Some(Box::new(|mut base| {
            base.diagnostics.push(ResourceDiagnostic {
                level: DiagnosticLevel::Warning,
                message: "skills override ran".to_owned(),
                path: Some("<overridden>".to_owned()),
                collision: None,
            });
            base
        })),
        prompts_override: Some(Box::new(|mut base| {
            base.diagnostics.push(ResourceDiagnostic {
                level: DiagnosticLevel::Warning,
                message: "prompts override ran".to_owned(),
                path: Some("<overridden>".to_owned()),
                collision: None,
            });
            base
        })),
        themes_override: Some(Box::new(|mut base| {
            base.diagnostics.push(ResourceDiagnostic {
                level: DiagnosticLevel::Warning,
                message: "themes override ran".to_owned(),
                path: Some("<overridden>".to_owned()),
                collision: None,
            });
            base
        })),
        agents_files_override: Some(Box::new(|mut base: Vec<ContextFile>| {
            base.push(ContextFile {
                path: "<overridden>".to_owned(),
                content: "agents files override ran\n".to_owned(),
            });
            base
        })),
        system_prompt_override: Some(Box::new(|base: Option<String>| {
            Some(format!(
                "{}system prompt override ran\n",
                base.unwrap_or_default()
            ))
        })),
        append_system_prompt_override: Some(Box::new(|mut base: Vec<String>| {
            base.push("append system prompt override ran\n".to_owned());
            base
        })),
        ..ResourceLoaderOptions::new(&cwd, &agent_dir)
    });
    override_loader
        .reload(&ResourceLoaderReloadOptions::default())
        .await
        .expect("the overrides reload succeeds");
    let overrides = loader_json(&override_loader);

    // The two context-file walks.
    let quiet = |_: &str| {};
    let context_files = load_project_context_files(
        &ProjectContextFilesOptions {
            cwd: format!("{root}/ctx/repo/sub"),
            agent_dir: format!("{root}/ctx/agent"),
        },
        &quiet,
    );
    let worktree_files = load_project_context_files(
        &ProjectContextFilesOptions {
            cwd: format!("{root}/worktree/main/feature/src"),
            agent_dir: format!("{root}/ctx/agent"),
        },
        &quiet,
    );

    // The install-warning text for all three scopes, and the built-in predicate.
    let install_warnings: Vec<String> = [
        ("npm:missing", SourceScope::User),
        ("npm:missing", SourceScope::Project),
        ("git:example/missing", SourceScope::Temporary),
    ]
    .into_iter()
    .zip([
        "npm exited with code 1",
        "npm exited with code 1",
        "git clone failed",
    ])
    .map(|((source, scope), message)| {
        format_package_install_warning(&PackageInstallFailure {
            source: source.to_owned(),
            scope,
            message: message.to_owned(),
        })
    })
    .collect();
    let builtin_checks = vec![
        is_builtin_extension(&builtin("a", false)),
        is_builtin_extension(&named("b", tool_factory("b"))),
        is_builtin_extension(&InlineExtension::Factory(throwing_factory())),
    ];

    json!({
        "plain": plain,
        "extended": extended,
        "reloaded": reloaded,
        "untrusted": untrusted,
        "settingsDisabled": settings_disabled,
        "flags": flags,
        "noExtensions": no_extensions,
        "overrides": overrides,
        "contextFiles": context_files
            .iter()
            .map(|file| json!({ "path": file.path, "content": file.content }))
            .collect::<Vec<Value>>(),
        "worktreeFiles": worktree_files
            .iter()
            .map(|file| json!({ "path": file.path, "content": file.content }))
            .collect::<Vec<Value>>(),
        "installWarnings": install_warnings,
        "builtinChecks": builtin_checks,
    })
}

#[tokio::test]
async fn the_resource_loader_matches_the_recorded_scenarios() {
    let mut expected: Value = serde_json::from_str(FIXTURE).expect("the fixture is JSON");
    let root = temp_root();
    write_tree(&root, &expected["tree"]);

    let previous_home = std::env::var("HOME").ok();
    unsafe_env_set("HOME", &format!("{root}/home"));
    set_terminal_colors(terminal_colors());

    let actual = run_scenarios(&root).await;

    match previous_home {
        Some(home) => unsafe_env_set("HOME", &home),
        None => unsafe_env_remove("HOME"),
    }
    let _ = std::fs::remove_dir_all(&root);

    let mut actual = actual;
    substitute(&root, &mut actual);
    normalize_parser_messages(&mut expected);
    normalize_parser_messages(&mut actual);

    for (label, expected) in expected.as_object().expect("the fixture is an object") {
        if label == "tree" {
            continue;
        }
        let actual = actual
            .get(label)
            .unwrap_or_else(|| panic!("the run did not produce {label}"));
        assert_matches(expected, actual, label);
    }
}
