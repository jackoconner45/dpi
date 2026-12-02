// The extension loader's observable behaviour, against a tree the original TypeScript also loaded.
//
// `tools/suites/coding_agent_extension_loader.mjs` builds a two-directory extension tree, runs the real
// `discoverAndLoadExtensions`, and records what it saw: which files loaded, in which tier, with which
// `sourceInfo`, `hidden` and `replaceable`, what each registered, the exact text of both failure shapes, the
// synthetic paths an inline extension loads under, the registration surface's refusals, and the flag-default
// precedence. This file builds the same tree and asserts the same answers.
//
// Two things the fixture deliberately does not record, and this file therefore does not assert:
//
//   * **Directory order.** `readdirSync` and `std::fs::read_dir` return the filesystem's order, so a fixture
//     holding it would never compare. The loaded set is compared sorted, and the precedence the loader
//     *decides* - every project extension before every agent-directory one before every configured one - is
//     asserted from the recorded tiers.
//   * **A scripted extension's commands as invocable.** The handler body lives in the extension's VM and the
//     engine's dispatch is event-shaped, so a command's handler answers with an error. The name and
//     description are what the record carries, which is what the startup list reads.
//
// The extension sources are CommonJS (`module.exports = function (api) {...}`) on both sides: jiti transpiles
// it and the engine's shim provides `module`, so the two loaders read byte-identical inputs. The files are
// `.ts`, so this also covers discovery of TypeScript extensions and the type-erasure pass: the sources are
// already JavaScript, and stripping them is the no-op a `.ts` file with no annotations gets.
//
// Usage (the suite is not registered in `tools/gen-golden.mjs`):
//   node --input-type=module -e "const {writeFileSync}=await import('node:fs'); \
//     const suite=await import('./tools/suites/coding_agent_extension_loader.mjs'); \
//     writeFileSync('crates/dpi-coding-agent/tests/fixtures/coding_agent_extension_loader.json', \
//       JSON.stringify(await suite.generate(), null, '\t'))"

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use dpi_coding_agent::core::extensions::loader::{
    ExtensionApi, FileModuleLoader, LoadContext, create_extension_runtime,
    discover_and_load_extensions, load_extension_from_factory, load_extensions,
};
use dpi_coding_agent::core::extensions::types::{
    ExtensionFlag, ExtensionRuntimeState, FlagValue, RUNTIME_NOT_INITIALIZED,
    RUNTIME_NOT_INITIALIZED_PROMISE, STALE_CONTEXT_MESSAGE,
};
use dpi_coding_agent::extensions::ExtensionMode;
use serde_json::Value;

mod extension_fixture_sources;

/// A directory under the system temp directory, removed when the test ends.
struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "dpi-ext-loader-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("the temp root is creatable");
        Self { root }
    }

    /// The root as a string with no trailing separator, which is what the discovered paths start with.
    fn root_text(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("the fixture directory is creatable");
        }
        std::fs::write(&path, content).expect("the fixture file is writable");
    }

    /// A path as the fixture spells it: relative to the temp root, `/` for the root itself.
    fn relative(&self, path: &Path) -> String {
        match path.strip_prefix(&self.root) {
            Ok(rest) => {
                let text = format!("/{}", rest.to_string_lossy());
                if text == "/" { "/".to_owned() } else { text }
            }
            Err(_) => path.to_string_lossy().into_owned(),
        }
    }

    fn text(&self, relative: &str) -> String {
        self.root.join(relative).to_string_lossy().into_owned()
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The recorded fixture.
fn fixture() -> Option<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_extension_loader.json");
    let text = std::fs::read_to_string(&path).ok()?;
    Some(serde_json::from_str(&text).expect("the fixture is JSON"))
}

/// The tree both sides build, so the two trees are the same inputs.
fn build_tree(tree: &TempTree) {
    for (path, source) in extension_fixture_sources::fixture_sources() {
        tree.write(path, &source);
    }
    tree.write("work/.dpi/extensions/notes.md", "not an extension\n");
    tree.write(
        "agent/extensions/pkg/package.json",
        "{\"name\":\"pkg\",\"dpi\":{\"extensions\":[\"one.ts\",\"missing.ts\"]}}",
    );
    tree.write(
        "agent/extensions/pkg2/package.json",
        "{\"name\":\"pkg2\",\"dpi\":{\"extensions\":[\"missing.ts\"]}}",
    );
    tree.write(
        "configured/with-manifest/package.json",
        "{\"name\":\"with-manifest\",\"dpi\":{\"extensions\":[\"entry.ts\"]}}",
    );
}

/// One loaded extension, in the shape the fixture records.
#[derive(Debug, PartialEq, Eq)]
struct LoadedRecord {
    path: String,
    tier: String,
    source: String,
    scope: String,
    origin: String,
    base_dir: Option<String>,
    hidden: Option<bool>,
    replaceable: Option<bool>,
    handlers: Vec<String>,
    tools: Vec<String>,
    commands: Vec<(String, Option<String>)>,
    flags: Vec<(String, String, Option<String>)>,
    shortcuts: Vec<String>,
}

impl LoadedRecord {
    fn from_extension(
        tree: &TempTree,
        extension: &dpi_coding_agent::core::extensions::types::LoadedExtension,
    ) -> Self {
        let path = extension.path.clone();
        let resolved = PathBuf::from(&extension.resolved_path);
        let project = tree.root.join("work/.dpi/extensions");
        let global = tree.root.join("agent/extensions");
        let tier = if resolved.starts_with(&project) {
            "project"
        } else if resolved.starts_with(&global) {
            "global"
        } else {
            "configured"
        };
        Self {
            path,
            tier: tier.to_owned(),
            source: extension.source_info.source.clone(),
            scope: extension.source_info.scope.as_str().to_owned(),
            origin: extension.source_info.origin.as_str().to_owned(),
            base_dir: extension
                .source_info
                .base_dir
                .as_ref()
                .map(|base| tree.relative(Path::new(base))),
            hidden: None,
            replaceable: None,
            handlers: extension.handler_tags.clone(),
            tools: extension.tools.clone(),
            commands: extension
                .commands
                .iter()
                .map(|command| {
                    (
                        command.name.clone(),
                        (!command.description.is_empty()).then(|| command.description.clone()),
                    )
                })
                .collect(),
            flags: extension
                .flags
                .iter()
                .map(|flag| {
                    (
                        flag.name().to_owned(),
                        flag.kind().to_owned(),
                        match flag.default_value() {
                            Some(FlagValue::String(value)) => Some(value),
                            Some(FlagValue::Boolean(value)) => Some(value.to_string()),
                            None => None,
                        },
                    )
                })
                .collect(),
            shortcuts: extension
                .shortcuts
                .iter()
                .map(|shortcut| shortcut.shortcut.as_str().to_owned())
                .collect(),
        }
    }
}

/// The recorded extensions, keyed by path, with the keys relativized the same way.
fn recorded_extensions(fixture: &Value, tree: &TempTree) -> BTreeMap<String, LoadedRecord> {
    fixture["discovery"]["extensions"]
        .as_array()
        .expect("extensions is an array")
        .iter()
        .map(|row| {
            let path = row["path"].as_str().expect("a path").to_owned();
            let absolute = tree.text(path.trim_start_matches('/'));
            let record = LoadedRecord {
                path: absolute.clone(),
                tier: row["tier"].as_str().expect("a tier").to_owned(),
                source: row["sourceInfo"]["source"]
                    .as_str()
                    .expect("a source")
                    .to_owned(),
                scope: row["sourceInfo"]["scope"]
                    .as_str()
                    .expect("a scope")
                    .to_owned(),
                origin: row["sourceInfo"]["origin"]
                    .as_str()
                    .expect("an origin")
                    .to_owned(),
                // Both sides hold the directory relative to the temp root, so the fixture is stable.
                base_dir: row["sourceInfo"]["baseDir"].as_str().map(str::to_owned),
                hidden: row["hidden"].as_bool(),
                replaceable: row["replaceable"].as_bool(),
                handlers: strings(&row["handlers"]),
                tools: strings(&row["tools"]),
                commands: row["commands"]
                    .as_array()
                    .expect("commands is an array")
                    .iter()
                    .map(|command| {
                        (
                            command["name"].as_str().expect("a name").to_owned(),
                            command["description"].as_str().map(str::to_owned),
                        )
                    })
                    .collect(),
                flags: row["flags"]
                    .as_array()
                    .expect("flags is an array")
                    .iter()
                    .map(|flag| {
                        (
                            flag["name"].as_str().expect("a name").to_owned(),
                            flag["type"].as_str().expect("a type").to_owned(),
                            flag["default"].as_str().map(str::to_owned),
                        )
                    })
                    .collect(),
                shortcuts: strings(&row["shortcuts"]),
            };
            (absolute, record)
        })
        .collect()
}

/// A JSON array of strings.
fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("a string array")
        .iter()
        .map(|entry| entry.as_str().expect("a string").to_owned())
        .collect()
}

/// The tree, the loaded records by path, and the diagnostics the load reported.
type RecordedTree = (
    TempTree,
    BTreeMap<String, LoadedRecord>,
    Vec<(String, String)>,
);

/// The tree both sides build, loaded through the port.
fn load_recorded_tree() -> Option<RecordedTree> {
    // Absent fixture: the caller skips, which is how the crate's oracle tests behave here.
    fixture()?;
    let tree = TempTree::new();
    build_tree(&tree);
    let cwd = tree.text("work");
    let agent_dir = tree.text("agent");
    let configured = vec![
        tree.text("configured/with-manifest"),
        tree.text("configured/loose"),
        tree.text("configured/plain.ts"),
    ];
    let event_bus: dpi_coding_agent::core::extensions::loader::SharedEventBus =
        std::sync::Arc::new(dpi_coding_agent::event_bus::create_event_bus());
    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime")
        .block_on(discover_and_load_extensions(
            &configured,
            &cwd,
            &agent_dir,
            event_bus,
            &FileModuleLoader,
        ));
    let ours: BTreeMap<String, LoadedRecord> = result
        .extensions
        .iter()
        .map(|extension| {
            let record = LoadedRecord::from_extension(&tree, extension);
            (record.path.clone(), record)
        })
        .collect();
    let errors = result
        .errors
        .iter()
        .map(|error| (error.path.clone(), error.error.clone()))
        .collect();
    Some((tree, ours, errors))
}

/// The ported discovery finds the recorded extensions with the recorded provenance and registrations.
#[test]
fn discovery_matches_the_originals() {
    let Some((tree, ours, _errors)) = load_recorded_tree() else {
        eprintln!(
            "skipped: the fixture is absent; see this file's header for the regeneration command"
        );
        return;
    };
    let fixture = fixture().expect("the fixture is readable");
    let theres = recorded_extensions(&fixture, &tree);
    let missing: Vec<&String> = theres
        .keys()
        .filter(|path| !ours.contains_key(*path))
        .collect();
    let extra: Vec<&String> = ours
        .keys()
        .filter(|path| !theres.contains_key(*path))
        .collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "the loaded set differs: missing {missing:?}, extra {extra:?}"
    );
    for (path, theirs) in &theres {
        assert_eq!(&ours[path], theirs, "{path} differs");
    }
}

/// The precedence the loader decides: project, then the agent directory, then the configured paths.
#[test]
fn the_tiers_load_in_the_originals_order() {
    let Some((tree, ours, _errors)) = load_recorded_tree() else {
        eprintln!("skipped: the fixture is absent");
        return;
    };
    let fixture = fixture().expect("the fixture is readable");
    let order = ["project", "global", "configured"];
    let rank = |tier: &str| {
        order
            .iter()
            .position(|known| *known == tier)
            .unwrap_or(order.len())
    };
    let recorded: Vec<&str> = fixture["discovery"]["tierOrder"]
        .as_array()
        .expect("tierOrder is an array")
        .iter()
        .map(|tier| tier.as_str().expect("a tier"))
        .collect();
    assert!(
        !recorded.is_empty(),
        "the fixture records no load order, so this test would be vacuous"
    );
    assert_eq!(
        recorded.iter().map(|tier| rank(tier)).collect::<Vec<_>>(),
        {
            let mut sorted = recorded.iter().map(|tier| rank(tier)).collect::<Vec<_>>();
            sorted.sort_unstable();
            sorted
        },
        "the original loads every project extension before every agent-directory one, then the configured ones"
    );
    let theres = recorded_extensions(&fixture, &tree);
    for (path, record) in &ours {
        assert_eq!(
            &record.tier, &theres[path].tier,
            "{path} loaded from the wrong directory"
        );
    }
}

/// The recorded path of one fixture row, as an absolute path under the tree.
fn row_path(row: &Value, tree: &TempTree) -> String {
    tree.text(
        row["path"]
            .as_str()
            .expect("a path")
            .trim_start_matches('/'),
    )
}

/// Both failure shapes are the original's, and a failing extension does not stop the ones after it.
///
/// The prefix and the cause are compared, not the whole sentence: the original's `error.message` is the
/// thrown text alone, while the port's engine adds its own framing and the QuickJS stack
/// (`the extension failed to load: the extension factory threw: broken: factory exploded\n    at ...`).
/// Recovering the original's sentence would mean parsing another engine's message, so the decided parts are
/// what is asserted: which of the two shapes it is, and that the thrown text survives.
#[test]
fn a_failing_extension_is_isolated_and_reported_verbatim() {
    let Some((tree, ours, errors)) = load_recorded_tree() else {
        eprintln!("skipped: the fixture is absent");
        return;
    };
    let fixture = fixture().expect("the fixture is readable");
    let expected: Vec<(String, String)> = fixture["discovery"]["errors"]
        .as_array()
        .expect("errors is an array")
        .iter()
        .map(|row| {
            (
                row_path(row, &tree),
                row["error"]
                    .as_str()
                    .expect("an error")
                    .replace("<temp>", &tree.root_text()),
            )
        })
        .collect();
    assert_eq!(
        errors.len(),
        expected.len(),
        "the number of reported failures differs"
    );
    for (path, recorded) in &expected {
        let ours_error = errors
            .iter()
            .find(|(reported, _)| reported == path)
            .map(|(_, error)| error)
            .unwrap_or_else(|| panic!("{path} was not reported"));
        let (prefix, cause) =
            if let Some(rest) = recorded.strip_prefix("Failed to load extension: ") {
                ("Failed to load extension: ", rest)
            } else if let Some(rest) =
                recorded.strip_prefix("Extension does not export a valid factory function: ")
            {
                ("Extension does not export a valid factory function: ", rest)
            } else {
                panic!("{recorded} is neither of the original's two failure shapes")
            };
        assert!(
            ours_error.starts_with(prefix),
            "{path}: expected the {prefix:?} shape, got {ours_error:?}"
        );
        assert!(
            ours_error.contains(cause.trim()),
            "{path}: the thrown text {cause:?} is missing from {ours_error:?}"
        );
    }
    assert!(
        !ours.is_empty(),
        "the extensions after the failures must still load"
    );
    assert!(
        expected
            .iter()
            .any(|(_, error)| error.starts_with("Failed to load extension:")),
        "the factory-failure shape is not covered"
    );
    assert!(
        expected
            .iter()
            .any(|(_, error)| error
                .starts_with("Extension does not export a valid factory function:")),
        "the missing-factory shape is not covered"
    );
}

/// A manifest beats `index.ts`, a declared entry that does not exist is dropped, and a list that filters to
/// nothing falls back to `index.ts`.
#[test]
fn the_manifest_rules_are_the_originals() {
    let Some((tree, ours, _errors)) = load_recorded_tree() else {
        eprintln!("skipped: the fixture is absent");
        return;
    };
    let fixture = fixture().expect("the fixture is readable");
    let theres = recorded_extensions(&fixture, &tree);

    // The manifest's surviving entry loads; the declared but missing one does not; `pkg` has no `index.ts`.
    let manifest_entry = tree.text("agent/extensions/pkg/one.ts");
    let manifest_missing = tree.text("agent/extensions/pkg/missing.ts");
    assert!(
        ours.contains_key(&manifest_entry),
        "the manifest entry did not load"
    );
    assert!(
        theres.contains_key(&manifest_entry),
        "the original did not load the manifest entry, so the fixture is stale"
    );
    assert!(
        !ours.contains_key(&manifest_missing),
        "a declared entry that does not exist must be dropped"
    );

    // A manifest whose entries all filter out falls through to `index.ts`.
    let fallback = tree.text("agent/extensions/pkg2/index.ts");
    assert!(
        ours.contains_key(&fallback),
        "an empty manifest must fall back to index.ts"
    );

    // A configured directory with a manifest loads the manifest's entry and not its `index.ts`.
    let configured_entry = tree.text("configured/with-manifest/entry.ts");
    let configured_index = tree.text("configured/with-manifest/index.ts");
    assert!(ours.contains_key(&configured_entry));
    assert!(
        !ours.contains_key(&configured_index),
        "a configured directory with a manifest must not also load its index.ts"
    );

    // A configured directory with neither loads the files it holds, and a configured file loads itself.
    assert!(ours.contains_key(&tree.text("configured/loose/a.ts")));
    assert!(ours.contains_key(&tree.text("configured/loose/b.ts")));
    assert!(ours.contains_key(&tree.text("configured/plain.ts")));

    // A non-extension file in the directory is not loaded.
    assert!(
        !ours.keys().any(|path| path.ends_with("notes.md")),
        "a .md file must not be treated as an extension"
    );
}

/// An inline extension's synthetic path is the original's spelling, and its sourceInfo names it.
#[test]
fn inline_extensions_load_under_the_originals_paths() {
    let Some(fixture) = fixture() else {
        eprintln!("skipped: the fixture is absent");
        return;
    };
    let tree = TempTree::new();
    let context = LoadContext::new(&tree.root_text(), ExtensionMode::Print);
    let factory: dpi_coding_agent::core::extensions::types::ExtensionFactory =
        std::sync::Arc::new(|api: &ExtensionApi| {
            let handler: dpi_coding_agent::core::agent_session::extensions::CommandHandler =
                std::sync::Arc::new(
                    |_args: String, _host: &dyn dpi_coding_agent::extensions::ExtensionHost| {
                        Box::pin(async { Ok(()) })
                            as dpi_coding_agent::core::agent_session::extensions::CommandFuture
                    },
                );
            Box::pin(async move { api.register_command("inline", Some("inline command"), handler) })
        });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime");
    for row in fixture["inline"].as_array().expect("inline is an array") {
        let path = row["path"].as_str().expect("a path");
        let extension = runtime
            .block_on(load_extension_from_factory(
                std::sync::Arc::clone(&factory),
                &context,
                path,
            ))
            .expect("the inline factory succeeds");
        assert_eq!(extension.path, path, "the path is the one it was given");
        assert_eq!(
            extension.resolved_path, path,
            "an inline extension's resolved path is its synthetic path"
        );
        assert_eq!(
            extension.source_info.source,
            row["sourceInfo"]["source"].as_str().expect("a source"),
            "{path} has the wrong synthetic source"
        );
        assert_eq!(
            extension.source_info.scope.as_str(),
            "temporary",
            "a synthetic path has temporary scope"
        );
        let commands: Vec<&String> = extension
            .commands
            .iter()
            .map(|command| &command.name)
            .collect();
        assert_eq!(
            commands,
            strings(&row["commands"]).iter().collect::<Vec<&String>>(),
            "{path} registered the wrong commands"
        );
    }
}

/// Of two extensions declaring the same flag, the first one's default is the value.
#[test]
fn the_first_declared_flag_default_wins() {
    let Some((_tree, _ours, _errors)) = load_recorded_tree() else {
        eprintln!("skipped: the fixture is absent");
        return;
    };
    let fixture = fixture().expect("the fixture is readable");
    let recorded = fixture["discovery"]["flagValues"]
        .as_array()
        .expect("flagValues is an array");
    let Some(first) = recorded.first() else {
        panic!("the fixture records no flag value, so the precedence rule is untested");
    };
    let name = first[0].as_str().expect("a name");
    let value = first[1].as_str().expect("a value");
    assert_eq!(
        (name, value),
        ("shared", "project"),
        "the project directory loads first, so its default is the one that survives"
    );

    let tree = TempTree::new();
    build_tree(&tree);
    let cwd = tree.text("work");
    let agent_dir = tree.text("agent");
    let event_bus: dpi_coding_agent::core::extensions::loader::SharedEventBus =
        std::sync::Arc::new(dpi_coding_agent::event_bus::create_event_bus());
    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime")
        .block_on(discover_and_load_extensions(
            &[],
            &cwd,
            &agent_dir,
            event_bus,
            &FileModuleLoader,
        ));
    assert_eq!(
        result.runtime.flag_value("shared"),
        Some(FlagValue::String("project".to_owned())),
        "the port must keep the first declared default"
    );
}

/// The runtime before the runner binds answers with the original's messages.
#[test]
fn the_runtime_before_bind_reports_the_originals_errors() {
    let runtime = create_extension_runtime();
    // Every action method reports the long message, and so does `createContext`.
    assert_eq!(
        runtime.actions().err(),
        Some(RUNTIME_NOT_INITIALIZED.to_owned())
    );
    // `setModel` is the exception: its stub rejects with the short one.
    assert!(RUNTIME_NOT_INITIALIZED_PROMISE.ends_with("not initialized"));
    assert_ne!(RUNTIME_NOT_INITIALIZED_PROMISE, RUNTIME_NOT_INITIALIZED);
    // `assertActive` answers nothing wrong while the runtime is live.
    assert!(runtime.assert_active().is_ok());
    // A provider registration queues rather than failing.
    runtime
        .register_provider(
            "proxy",
            &dpi_coding_agent::core::extensions::types::ProviderConfig::default(),
            "/ext/a.ts",
        )
        .expect("queueing is not an error");
    assert_eq!(runtime.take_pending_provider_registrations().len(), 1);
    assert!(
        runtime.take_pending_provider_registrations().is_empty(),
        "taking the queue empties it"
    );
    // Invalidation keeps the first message, which is the one that names the cause.
    runtime.invalidate(Some("first"));
    runtime.invalidate(Some("second"));
    assert_eq!(runtime.assert_active().err(), Some("first".to_owned()));
    assert_eq!(runtime.actions().err(), Some("first".to_owned()));
    // The default message is the original's, verbatim.
    let fresh = create_extension_runtime();
    fresh.invalidate(None);
    assert_eq!(
        fresh.assert_active().err(),
        Some(STALE_CONTEXT_MESSAGE.to_owned())
    );
}

/// A flag declared during loading is applied at the commit, and an unregistered name reads as absent.
#[test]
fn a_declared_flag_default_is_applied_at_the_commit() {
    let Some(fixture) = fixture() else {
        eprintln!("skipped: the fixture is absent");
        return;
    };
    let tree = TempTree::new();
    let context = LoadContext::new(&tree.root_text(), ExtensionMode::Print);
    let factory: dpi_coding_agent::core::extensions::types::ExtensionFactory =
        std::sync::Arc::new(|api: &ExtensionApi| {
            let mut flag = ExtensionFlag::boolean("mine", api.path());
            if let ExtensionFlag::Boolean { default, .. } = &mut flag {
                *default = Some(true);
            }
            Box::pin(async move { api.register_flag(flag) })
        });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime");
    runtime
        .block_on(load_extension_from_factory(
            std::sync::Arc::clone(&factory),
            &context,
            "<inline:flags>",
        ))
        .expect("the factory succeeds");
    assert_eq!(
        context.runtime.flag_value("mine"),
        Some(FlagValue::Boolean(true)),
        "the declared default is applied at the commit"
    );
    assert_eq!(
        fixture["flagBeforeBind"]["runtimeValue"][0][1].as_bool(),
        Some(true),
        "the original applies the same default"
    );

    // `getFlag` answers `None` for a name this extension did not register.
    let api = ExtensionApi::new(
        "<inline:flag-read>",
        &tree.root_text(),
        create_extension_runtime(),
        std::sync::Arc::new(dpi_coding_agent::event_bus::create_event_bus()),
    );
    assert_eq!(api.get_flag("not-mine"), Ok(None));
    assert_eq!(
        fixture["unregisteredFlag"]["loaded"].as_bool(),
        Some(true),
        "the original reads an unregistered flag without throwing"
    );
}

/// The registration refusals a Rust factory can still express are the original's text.
///
/// Three of the fixture's five cannot happen here and that is a decision, not a gap: `commandWithoutHandler`
/// is unrepresentable because the handler is a parameter, `flagDefaultTypeMismatch` because
/// [`ExtensionFlag`] pairs a flag's type with its default, and `providerByNameWithoutConfig` because a
/// configuration is a parameter too. The two that remain are the ones a value can still get wrong.
#[test]
fn the_registration_refusals_a_rust_factory_can_express_are_the_originals() {
    let Some(fixture) = fixture() else {
        eprintln!("skipped: the fixture is absent");
        return;
    };
    let runtime = create_extension_runtime();
    let api = ExtensionApi::new(
        "<inline:refusals>",
        "/work",
        runtime,
        std::sync::Arc::new(dpi_coding_agent::event_bus::create_event_bus()),
    );
    let empty_name = api
        .register_command(
            "",
            None,
            std::sync::Arc::new(
                |_args: String, _host: &dyn dpi_coding_agent::extensions::ExtensionHost| {
                    Box::pin(async { Ok(()) })
                        as dpi_coding_agent::core::agent_session::extensions::CommandFuture
                },
            ),
        )
        .expect_err("an empty command name is refused");
    let recorded_empty_name = fixture["refusals"]["emptyCommandName"]
        .as_str()
        .expect("a recorded message");
    assert_eq!(
        empty_name,
        recorded_empty_name.replace("<inline:emptyCommandName>", "<inline:refusals>"),
        "the empty-name refusal is the original's text"
    );

    // A non-object parameter schema is the other refusal a caller can still express.
    let tool = dpi_coding_agent::extensions::ToolDefinition::new(
        "arr",
        "d",
        dpi_coding_agent::typebox::Schema::String {
            min_length: None,
            pattern: None,
            annotations: dpi_coding_agent::typebox::Annotations::default(),
        },
    );
    let refusal = api
        .register_tool(&tool)
        .expect_err("a non-object parameter schema is refused");
    let recorded_tool = fixture["refusals"]["toolWithArrayParameters"]
        .as_str()
        .expect("a recorded message");
    assert_eq!(
        refusal,
        recorded_tool.replace("<inline:toolWithArrayParameters>", "<inline:refusals>"),
        "the parameter-schema refusal is the original's text"
    );
}

/// A load with no paths produces nothing and reports nothing.
#[test]
fn an_empty_load_is_empty() {
    let Some(fixture) = fixture() else {
        eprintln!("skipped: the fixture is absent");
        return;
    };
    let tree = TempTree::new();
    let context = LoadContext::new(&tree.root_text(), ExtensionMode::Print);
    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime")
        .block_on(load_extensions(&[], &context, &FileModuleLoader));
    assert_eq!(
        (
            result.extensions.len(),
            result.errors.len(),
            result.warnings.len()
        ),
        (
            fixture["empty"]["extensions"].as_u64().expect("a count") as usize,
            fixture["empty"]["errors"].as_u64().expect("a count") as usize,
            fixture["empty"]["warnings"].as_u64().expect("a count") as usize,
        )
    );
}

/// A `LoadedExtension`'s tier is decided by the directory it came from, which is the whole precedence rule.
#[test]
fn a_loaded_extension_reports_the_directory_it_came_from() {
    let Some((_tree, ours, _errors)) = load_recorded_tree() else {
        eprintln!("skipped: the fixture is absent");
        return;
    };
    assert!(ours.values().any(|record| record.tier == "project"));
    assert!(ours.values().any(|record| record.tier == "global"));
    assert!(ours.values().any(|record| record.tier == "configured"));
    // Every scripted extension records the tag it registered, which is what `hasHandlers` answers from.
    for record in ours.values() {
        let declares_handlers = record.commands.iter().any(|(name, _)| name != "shared");
        if declares_handlers {
            assert_eq!(
                record.handlers,
                vec!["session_start".to_owned()],
                "{} did not record its handler tag",
                record.path
            );
        }
    }
    // An unbound runtime is still a runtime: the load finished.
    let _: &ExtensionRuntimeState = &create_extension_runtime();
}
