// The oracle: `core/package-manager.ts` and `package-manager-cli.ts` against the original's answers.
//
// Every expectation in `tests/fixtures/coding_agent_package_manager.json` was recorded by
// `tools/suites/coding_agent_package_manager.mjs`, which builds a temporary package tree, runs the real
// `DefaultPackageManager` over it, and records what came back. The test **rebuilds that tree** and
// re-runs the port, rather than reading the recorded answers.
//
// What makes the comparison strict:
//
//   * The tree travels in the fixture, and the recorded paths carry `<root>` where the generator's
//     temporary directory was, so the same expectations hold under this test's own root.
//   * A resolved list is compared by path, and each entry's `enabled` flag and full provenance
//     (`source`, `scope`, `origin`, `baseDir`, `changelogPath`, `packageRoot`) are compared member by
//     member, including which members are *absent*.
//   * The install scenarios do not fake npm's behaviour: they point `npmCommand` at a node script that
//     records its argv and cwd and exits with a chosen code. What is compared is the command the port
//     built - the exact flags, the install root, the working directory - and the failure text the
//     manager classified it into, which is the decision the original makes.
//   * The CLI scenarios compare stdout, stderr and the exit code as the original wrote them, and the
//     settings documents the command left behind.
//
// What is deliberately not covered:
//
//   * **`DPI_OFFLINE`.** Two recorded scenarios set it, and this test skips them: an integration test
//     cannot set the process environment without an `unsafe` call, and the crate denies `unsafe`. The
//     flag's rule is `is_offline_mode_enabled`'s, one comparison against four spellings.
//   * **git installs and updates.** They need a remote; the recorded scenarios cover the local, npm and
//     filter paths, and the git *source parser* is covered by `coding_agent_util.rs`'s oracle.
//   * **`resourcePrecedenceRank`.** It is private in the original, so it cannot be recorded; precedence
//     is asserted through the metadata that survives a duplicate path (first wins, and the first entry
//     is the highest precedence) and by the unit test in the module.

use std::path::PathBuf;

use dpi_coding_agent::config::InstallRuntime;
use dpi_coding_agent::core::package_manager::{
    DefaultPackageManager, InstalledScope, PackageCommandOutput, PackageInstallFailure,
    PackageManagerOptions, PackageSource, ProgressEvent, ResolveExtensionSourcesOptions,
    ResolvedPaths, ResolvedResource,
};
use dpi_coding_agent::core::source_info::{SourceOrigin, SourceScope};
use dpi_coding_agent::package_manager_cli::{
    ModelCatalogRefresh, PackageCommandContext, ProviderRefreshFailure, handle_package_command,
};
use dpi_coding_agent::settings_manager::{FileSettingsStorage, NoLock, SettingsManager};
use dpi_coding_agent::utils::paths::PathPlatform;
use serde_json::Value;

/// A fresh copy of the fixture's tree, removed when the guard drops.
struct Tree {
    root: PathBuf,
}

impl Tree {
    /// Writes the fixture's recorded tree under a new temporary root.
    fn build(fixture: &Value, name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("dpi-pm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for entry in fixture["tree"].as_array().expect("tree is an array") {
            let path = entry["path"].as_str().expect("a path");
            let text = entry["text"].as_str().expect("text");
            let full = root.join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("the tree's directories are creatable");
            }
            std::fs::write(&full, text).expect("the tree's files are writable");
        }
        Self { root }
    }

    /// The root, canonicalized: the recorded `<root>` is the generator's real path.
    fn path(&self) -> String {
        std::fs::canonicalize(&self.root)
            .expect("the tree exists")
            .to_string_lossy()
            .into_owned()
    }

    /// A fixture string with `<root>` and `<cwd>` filled in.
    fn subst(&self, text: &str) -> String {
        let cwd = std::env::current_dir()
            .expect("the test has a working directory")
            .to_string_lossy()
            .into_owned();
        text.replace("<root>", &self.path()).replace("<cwd>", &cwd)
    }

    /// A fixture value with `<root>` and `<cwd>` filled in, member by member.
    fn subst_value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.subst(text)),
            Value::Array(entries) => Value::Array(
                entries
                    .iter()
                    .map(|entry| self.subst_value(entry))
                    .collect(),
            ),
            Value::Object(members) => Value::Object(
                members
                    .iter()
                    .map(|(key, member)| (key.clone(), self.subst_value(member)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    /// Writes the two settings documents a scenario configures.
    fn write_settings(&self, global: &Value, project: &Value) {
        let global = &self.subst_value(global);
        let project = &self.subst_value(project);
        std::fs::write(
            self.root.join("agent").join("settings.json"),
            serde_json::to_string(global).expect("settings serialize"),
        )
        .expect("the global settings file is writable");
        let config_dir = self.root.join("project").join(".dpi");
        std::fs::create_dir_all(&config_dir).expect("the project config directory is creatable");
        std::fs::write(
            config_dir.join("settings.json"),
            serde_json::to_string(project).expect("settings serialize"),
        )
        .expect("the project settings file is writable");
    }

    /// The stub npm's configuration: where it logs, and the code it exits with.
    fn configure_stub(&self, exit_code: i64) {
        let log = self.root.join("stub-log.json");
        std::fs::write(&log, "").expect("the stub log is writable");
        std::fs::write(
            self.root.join("stub-config.json"),
            serde_json::json!({ "log": log.to_string_lossy(), "exit": exit_code }).to_string(),
        )
        .expect("the stub configuration is writable");
    }

    /// The stub's log: one entry per command it was asked to run.
    fn stub_commands(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.root.join("stub-log.json")).unwrap_or_default();
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("the stub wrote JSON"))
            .collect()
    }

    /// A settings manager over the tree's two documents.
    fn settings(&self, trusted: bool) -> SettingsManager {
        let storage = FileSettingsStorage::new(
            &self.root.join("project"),
            &self.root.join("agent"),
            ".dpi",
            Box::new(NoLock),
        );
        SettingsManager::new(Box::new(storage), trusted)
    }

    /// A package manager over the tree.
    fn manager(&self, builtin_extensions: &[String]) -> DefaultPackageManager {
        DefaultPackageManager::new(PackageManagerOptions {
            command_output: PackageCommandOutput::Inherit,
            builtin_extensions: builtin_extensions.to_vec(),
            home_dir: Some(self.root.join("home").to_string_lossy().into_owned()),
            platform: PathPlatform::Posix,
            ..PackageManagerOptions::new(
                self.root.join("project").to_string_lossy().into_owned(),
                self.root.join("agent").to_string_lossy().into_owned(),
            )
        })
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_package_manager.json");
    let text = std::fs::read_to_string(&path).expect(
        "run node tools/suites/coding_agent_package_manager.mjs > \
         crates/dpi-coding-agent/tests/fixtures/coding_agent_package_manager.json to create the fixture",
    );
    serde_json::from_str(&text).expect("the fixture is JSON")
}

fn scope(name: &str) -> SourceScope {
    match name {
        "user" => SourceScope::User,
        "project" => SourceScope::Project,
        "temporary" => SourceScope::Temporary,
        other => panic!("unknown scope {other}"),
    }
}

fn origin(name: &str) -> SourceOrigin {
    match name {
        "package" => SourceOrigin::Package,
        "top-level" => SourceOrigin::TopLevel,
        other => panic!("unknown origin {other}"),
    }
}

/// One resolved entry's provenance, compared member by member.
fn assert_metadata(
    actual: &dpi_coding_agent::core::package_manager::PathMetadata,
    expected: &Value,
    tree: &Tree,
    at: &str,
) {
    assert_eq!(
        actual.source,
        expected["source"].as_str().expect("a source"),
        "{at}: metadata.source"
    );
    assert_eq!(
        actual.scope,
        scope(expected["scope"].as_str().expect("a scope")),
        "{at}: metadata.scope"
    );
    assert_eq!(
        actual.origin,
        origin(expected["origin"].as_str().expect("an origin")),
        "{at}: metadata.origin"
    );
    assert_eq!(
        actual.base_dir,
        expected["baseDir"].as_str().map(|dir| tree.subst(dir)),
        "{at}: metadata.baseDir"
    );
    assert_eq!(
        actual.changelog_path,
        expected["changelogPath"]
            .as_str()
            .map(|path| tree.subst(path)),
        "{at}: metadata.changelogPath"
    );
    assert_eq!(
        actual.package_root,
        expected["packageRoot"]
            .as_str()
            .map(|path| tree.subst(path)),
        "{at}: metadata.packageRoot"
    );
}

/// One resolved list, sorted by path on both sides.
fn assert_resources(actual: &[ResolvedResource], expected: &Value, tree: &Tree, at: &str) {
    let mut actual: Vec<&ResolvedResource> = actual.iter().collect();
    actual.sort_by(|left, right| left.path.cmp(&right.path));
    let expected = expected.as_array().expect("a list of resources");
    assert_eq!(
        actual.len(),
        expected.len(),
        "{at}: {} entries, expected {}",
        actual.len(),
        expected.len()
    );
    for (entry, recorded) in actual.iter().zip(expected.iter()) {
        let path = tree.subst(recorded["path"].as_str().expect("a path"));
        assert_eq!(entry.path, path, "{at}: path");
        assert_eq!(
            entry.enabled,
            recorded["enabled"].as_bool().expect("an enabled flag"),
            "{at}: {path}: enabled"
        );
        assert_metadata(
            &entry.metadata,
            &recorded["metadata"],
            tree,
            &format!("{at}: {path}"),
        );
    }
}

fn assert_resolved(actual: &ResolvedPaths, expected: &Value, tree: &Tree, at: &str) {
    for (name, list) in [
        ("extensions", &actual.extensions),
        ("skills", &actual.skills),
        ("prompts", &actual.prompts),
        ("themes", &actual.themes),
    ] {
        assert_resources(list, &expected[name], tree, &format!("{at}/{name}"));
    }
    let failures = expected["installFailures"]
        .as_array()
        .expect("a list of failures");
    assert_eq!(
        actual.install_failures.len(),
        failures.len(),
        "{at}: install failure count"
    );
    for (failure, recorded) in actual.install_failures.iter().zip(failures.iter()) {
        assert_failure(failure, recorded, tree, at);
    }
}

fn assert_failure(failure: &PackageInstallFailure, recorded: &Value, tree: &Tree, at: &str) {
    assert_eq!(
        failure.source,
        tree.subst(recorded["source"].as_str().expect("a source"))
    );
    assert_eq!(
        failure.scope,
        scope(recorded["scope"].as_str().expect("a scope")),
        "{at}: failure scope"
    );
    assert_eq!(
        failure.message,
        tree.subst(recorded["message"].as_str().expect("a message")),
        "{at}: failure message"
    );
}

fn packages_of(settings: &dpi_coding_agent::settings_manager::Settings) -> Vec<PackageSource> {
    settings
        .get("packages")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(PackageSource::from_json)
                .collect()
        })
        .unwrap_or_default()
}

/// The `resolve()` scenarios: one per decision the resolver makes.
#[tokio::test]
async fn resolving_a_tree_matches_the_original() {
    let fixture = fixture();
    for scenario in fixture["resolve"].as_array().expect("scenarios") {
        let name = scenario["name"].as_str().expect("a name");
        let tree = Tree::build(&fixture, name);
        let settings = &scenario["settings"];
        tree.write_settings(&settings["global"], &settings["project"]);
        let builtin_extensions: Vec<String> = scenario["builtinExtensions"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|name| name.as_str().expect("a name").to_owned())
            .collect();
        let manager = tree.manager(&builtin_extensions);
        let settings_manager = tree.settings(settings["trusted"].as_bool().expect("trust"));
        let resolved = manager.resolve(&settings_manager).await;
        assert_resolved(&resolved, &scenario["expect"], &tree, name);
    }
}

/// `resolveExtensionSources`: `-e` and `--extension`, in each scope.
#[tokio::test]
async fn resolving_extension_sources_matches_the_original() {
    let fixture = fixture();
    for scenario in fixture["resolveExtensionSources"]
        .as_array()
        .expect("scenarios")
    {
        let name = scenario["name"].as_str().expect("a name");
        let tree = Tree::build(&fixture, &format!("ext-{name}"));
        tree.write_settings(&serde_json::json!({}), &serde_json::json!({}));
        let manager = tree.manager(&[]);
        let settings_manager = tree.settings(true);
        let sources: Vec<String> = scenario["sources"]
            .as_array()
            .expect("sources")
            .iter()
            .map(|source| source.as_str().expect("a source").to_owned())
            .collect();
        let options = ResolveExtensionSourcesOptions {
            local: scenario["options"]["local"].as_bool().expect("local"),
            temporary: scenario["options"]["temporary"]
                .as_bool()
                .expect("temporary"),
        };
        let resolved = manager
            .resolve_extension_sources(&sources, &settings_manager, options)
            .await;
        assert_resolved(&resolved, &scenario["expect"], &tree, name);
    }
}

/// `listConfiguredPackages` and `getInstalledPath`: the four source forms in both scopes.
#[test]
fn configured_sources_and_installed_paths_match_the_original() {
    let fixture = fixture();
    for scenario in fixture["sources"].as_array().expect("scenarios") {
        let name = scenario["name"].as_str().expect("a name");
        let tree = Tree::build(&fixture, &format!("sources-{name}"));
        let settings = &scenario["settings"];
        tree.write_settings(&settings["global"], &settings["project"]);
        let manager = tree.manager(&[]);
        let settings_manager = tree.settings(settings["trusted"].as_bool().expect("trust"));

        let configured = manager.list_configured_packages(&settings_manager);
        let recorded = scenario["expect"]["listConfiguredPackages"]
            .as_array()
            .expect("configured packages");
        assert_eq!(configured.len(), recorded.len(), "{name}: configured count");
        for (package, expected) in configured.iter().zip(recorded.iter()) {
            assert_eq!(
                package.source,
                tree.subst(expected["source"].as_str().expect("a source")),
                "{name}: configured source"
            );
            assert_eq!(
                package.scope.as_str(),
                expected["scope"].as_str().expect("a scope"),
                "{name}: configured scope"
            );
            assert_eq!(
                package.filtered,
                expected["filtered"].as_bool().expect("a filtered flag"),
                "{name}: configured filtered"
            );
            assert_eq!(
                package.installed_path,
                expected["installedPath"]
                    .as_str()
                    .map(|path| tree.subst(path)),
                "{name}: installed path"
            );
        }

        for entry in scenario["expect"]["installedPaths"]
            .as_array()
            .expect("paths")
        {
            let source = tree.subst(entry["source"].as_str().expect("a source"));
            for (field, scope) in [
                ("user", InstalledScope::User),
                ("project", InstalledScope::Project),
            ] {
                assert_eq!(
                    manager.get_installed_path(&settings_manager, &source, scope),
                    entry[field].as_str().map(|path| tree.subst(path)),
                    "{name}: getInstalledPath({source}, {field})"
                );
            }
        }
    }
}

/// `addSourceToSettings` and `removeSourceFromSettings`: the document each produces.
#[test]
fn settings_mutations_match_the_original() {
    let fixture = fixture();
    for scenario in fixture["mutations"].as_array().expect("scenarios") {
        let name = scenario["name"].as_str().expect("a name");
        let tree = Tree::build(&fixture, &format!("mutation-{name}"));
        let settings = &scenario["settings"];
        tree.write_settings(&settings["global"], &settings["project"]);
        let manager = tree.manager(&[]);
        let mut settings_manager = tree.settings(settings["trusted"].as_bool().expect("trust"));

        let source = tree.subst(scenario["operation"]["source"].as_str().expect("a source"));
        let local = scenario["operation"]["local"].as_bool().expect("local");
        let changed = match scenario["operation"]["kind"].as_str().expect("a kind") {
            "add" => manager
                .add_source_to_settings(&mut settings_manager, &source, local)
                .expect("the settings are writable"),
            "remove" => manager
                .remove_source_from_settings(&mut settings_manager, &source, local)
                .expect("the settings are writable"),
            other => panic!("unknown mutation {other}"),
        };
        assert_eq!(
            changed,
            scenario["expect"]["changed"]
                .as_bool()
                .expect("a changed flag"),
            "{name}: return value"
        );
        for (field, settings) in [
            ("globalPackages", settings_manager.global_settings()),
            ("projectPackages", settings_manager.project_settings()),
        ] {
            let actual: Vec<Value> = packages_of(settings)
                .iter()
                .map(PackageSource::to_json)
                .collect();
            assert_eq!(
                actual,
                scenario["expect"][field]
                    .as_array()
                    .expect("a package list")
                    .clone(),
                "{name}: {field}"
            );
        }
    }
}

/// The install path: what command the manager builds, and how a failure is classified.
///
/// `DPI_OFFLINE` cannot be set from this test (see the header), so the recorded offline scenario is
/// skipped by name rather than silently passing.
#[tokio::test]
async fn install_failures_and_commands_match_the_original() {
    let fixture = fixture();
    for scenario in fixture["installs"].as_array().expect("scenarios") {
        let name = scenario["name"].as_str().expect("a name");
        if scenario["offline"].as_bool() == Some(true) {
            eprintln!("skipped {name}: DPI_OFFLINE cannot be set from an integration test");
            continue;
        }
        let tree = Tree::build(&fixture, &format!("install-{name}"));
        let settings = &scenario["settings"];
        tree.write_settings(&settings["global"], &settings["project"]);
        tree.configure_stub(0);
        // The scenario's own exit code comes from the command it configures; the recorded message
        // carries it, and the stub's code is what makes the message reproducible.
        let exit_code = scenario["exitCode"].as_i64().unwrap_or(0);
        tree.configure_stub(exit_code);

        let mut manager = tree.manager(&[]);
        let settings_manager = tree.settings(true);
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded_events = std::sync::Arc::clone(&events);
        manager.set_progress_callback(Some(std::sync::Arc::new(move |event: &ProgressEvent| {
            if let Ok(mut events) = recorded_events.lock() {
                events.push(event.clone());
            }
        })));

        let resolved = manager.resolve(&settings_manager).await;
        assert_resolved(&resolved, &scenario["expect"], &tree, name);

        let events = events
            .lock()
            .expect("the event log is not poisoned")
            .clone();
        let expected_events = scenario["expect"]["events"].as_array().expect("events");
        assert_eq!(events.len(), expected_events.len(), "{name}: event count");
        for (event, expected) in events.iter().zip(expected_events.iter()) {
            assert_eq!(
                event.kind.as_str(),
                expected["type"].as_str().expect("an event type"),
                "{name}: event type"
            );
            assert_eq!(
                event.action.as_str(),
                expected["action"].as_str().expect("an action"),
                "{name}: event action"
            );
            assert_eq!(
                tree.subst(&event.source),
                tree.subst(expected["source"].as_str().expect("a source")),
                "{name}: event source"
            );
            assert_eq!(
                event.message.as_deref().map(|message| tree.subst(message)),
                expected["message"]
                    .as_str()
                    .map(|message| tree.subst(message)),
                "{name}: event message"
            );
        }

        let commands = tree.stub_commands();
        let expected_commands = scenario["expect"]["commands"].as_array().expect("commands");
        assert_eq!(
            commands.len(),
            expected_commands.len(),
            "{name}: command count"
        );
        for (command, expected) in commands.iter().zip(expected_commands.iter()) {
            let args: Vec<String> = command["args"]
                .as_array()
                .expect("args")
                .iter()
                .map(|argument| tree.subst(argument.as_str().expect("an argument")))
                .collect();
            let expected_args: Vec<String> = expected["args"]
                .as_array()
                .expect("args")
                .iter()
                .map(|argument| tree.subst(argument.as_str().expect("an argument")))
                .collect();
            assert_eq!(args, expected_args, "{name}: command args");
            assert_eq!(
                tree.subst(command["cwd"].as_str().expect("a cwd")),
                tree.subst(expected["cwd"].as_str().expect("a cwd")),
                "{name}: command cwd"
            );
        }

        for file in ["agent/npm/package.json", "agent/npm/.gitignore"] {
            let actual = std::fs::read_to_string(tree.root.join(file)).ok();
            assert_eq!(
                actual,
                scenario["expect"]["managedFiles"][file]
                    .as_str()
                    .map(str::to_owned),
                "{name}: {file}"
            );
        }
    }
}

/// `formatPackageInstallWarning`: the one-line startup warning for each failure shape.
#[test]
fn install_warnings_match_the_original() {
    let fixture = fixture();
    for case in fixture["warnings"].as_array().expect("warnings") {
        let recorded = &case["failure"];
        let failure = PackageInstallFailure {
            source: recorded["source"].as_str().expect("a source").to_owned(),
            scope: scope(recorded["scope"].as_str().expect("a scope")),
            message: recorded["message"].as_str().expect("a message").to_owned(),
        };
        assert_eq!(
            dpi_coding_agent::core::resource_loader::format_package_install_warning(&failure),
            case["warning"].as_str().expect("a warning"),
            "formatPackageInstallWarning({:?})",
            failure.source
        );
    }
}

/// The catalog refresh `--models` would run; the recorded scenarios never reach it.
struct NoCatalogRefresh;

#[async_trait::async_trait]
impl ModelCatalogRefresh for NoCatalogRefresh {
    async fn refresh(&self, _agent_dir: &str) -> Result<Vec<ProviderRefreshFailure>, String> {
        Ok(Vec::new())
    }
}

/// A command's stream, as the original's terminal would show it.
///
/// The original writes one `console.log` per line, so a stream is its lines joined with a newline and
/// closed by one - which is what this compares against, rather than a line list, because a blank line
/// the original printed must not disappear.
fn stream_text(lines: &[String]) -> String {
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

/// The CLI: what each argv produces on stdout, on stderr, as an exit code, and in the settings files.
#[tokio::test]
async fn package_commands_match_the_original() {
    let fixture = fixture();
    for scenario in fixture["cli"].as_array().expect("scenarios") {
        let name = scenario["name"].as_str().expect("a name");
        if scenario["offline"].as_bool() == Some(true) {
            eprintln!("skipped {name}: DPI_OFFLINE cannot be set from an integration test");
            continue;
        }
        let tree = Tree::build(&fixture, &format!("cli-{name}"));
        let settings = &scenario["settings"];
        tree.write_settings(&settings["global"], &settings["project"]);
        tree.configure_stub(0);

        let args: Vec<String> = scenario["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|argument| argument.as_str().expect("an argument").to_owned())
            .collect();
        let context = PackageCommandContext {
            cwd: tree.root.join("project").to_string_lossy().into_owned(),
            agent_dir: tree.root.join("agent").to_string_lossy().into_owned(),
            home_dir: Some(tree.root.join("home").to_string_lossy().into_owned()),
            platform: PathPlatform::Posix,
            version: "1.2.3".to_owned(),
            install_runtime: InstallRuntime::native(
                env!("CARGO_MANIFEST_DIR").to_owned(),
                "/usr/bin/node".to_owned(),
            ),
            project_trusted: true,
            latest_release: None,
            refresh_model_catalogs: &NoCatalogRefresh,
            columns: Some(80),
            entrypoint: None,
            entry_package_dir: None,
        };
        let outcome = handle_package_command(&args, &context).await;
        let expected = &scenario["expect"];

        assert_eq!(
            outcome.handled,
            expected["handled"].as_bool().expect("a handled flag"),
            "{name}: handled"
        );
        assert_eq!(
            outcome.exit_code,
            expected["exitCode"].as_i64().map(|code| code as i32),
            "{name}: exit code"
        );
        assert_eq!(
            stream_text(&outcome.stdout),
            tree.subst(expected["stdout"].as_str().expect("stdout")),
            "{name}: stdout"
        );
        assert_eq!(
            stream_text(&outcome.stderr),
            tree.subst(expected["stderr"].as_str().expect("stderr")),
            "{name}: stderr"
        );

        for (file, field) in [
            ("agent/settings.json", "globalAfter"),
            ("project/.dpi/settings.json", "projectAfter"),
        ] {
            let text =
                std::fs::read_to_string(tree.root.join(file)).expect("the settings file exists");
            let actual: Value = serde_json::from_str(&text).expect("the settings file is JSON");
            assert_eq!(
                actual,
                tree.subst_value(&expected[field]),
                "{name}: {field}"
            );
        }

        let commands = tree.stub_commands();
        let expected_commands = expected["commands"].as_array().expect("commands");
        assert_eq!(
            commands.len(),
            expected_commands.len(),
            "{name}: the commands the CLI ran"
        );
        for (command, recorded) in commands.iter().zip(expected_commands.iter()) {
            let args: Vec<String> = command["args"]
                .as_array()
                .expect("args")
                .iter()
                .map(|argument| tree.subst(argument.as_str().expect("an argument")))
                .collect();
            let expected_args: Vec<String> = recorded["args"]
                .as_array()
                .expect("args")
                .iter()
                .map(|argument| tree.subst(argument.as_str().expect("an argument")))
                .collect();
            assert_eq!(args, expected_args, "{name}: command args");
            assert_eq!(
                tree.subst(command["cwd"].as_str().expect("a cwd")),
                tree.subst(recorded["cwd"].as_str().expect("a cwd")),
                "{name}: command cwd"
            );
        }
    }
}
