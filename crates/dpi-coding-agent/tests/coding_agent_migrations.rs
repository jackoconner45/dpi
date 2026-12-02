// The oracle: `migrations.ts` against the filesystem it leaves behind.
//
// Every expectation in `tests/fixtures/coding_agent_migrations.json` was recorded by
// `tools/suites/coding_agent_migrations.mjs`, which builds a temporary agent directory, points
// `DPI_CODING_AGENT_DIR` at it, runs the real `runMigrations`, and records the printed lines, the
// returned members, and every file afterwards with its text and its mode. Nothing here is a
// hand-written expectation.
//
// What makes the comparison fair rather than convenient:
//
//   * **The tree, not the calls.** A migration is filesystem work; asserting "rename was called"
//     would pass with the wrong target. The comparison walks the same directory the original walked
//     and compares relative path, bytes and permission bits, so a rename to the wrong place, an
//     overwritten target and a lost `0o600` all fail.
//   * **The printed lines are compared in order.** "tools→bin before commands→prompts" is the
//     original's `runMigrations` order and a port that reorders it is a different program.
//   * **Idempotence is a recorded case.** `directAuthMigrateIsIdempotent` runs twice; the second run
//     must return no provider, which is what makes `auth.json`'s existence the guard.
//
// The suite runs every case in one process with the same environment variables a user has, so this
// test drives `run_migrations` once per case and restores the variables afterwards; the cases are
// sequential by construction (one `#[test]`).

use std::path::{Path, PathBuf};

use dpi_coding_agent::config::PackageInfo;
use dpi_coding_agent::migrations::{
    MigrationReport, deprecation_warning_lines, migrate_auth_to_auth_json,
    migrate_sessions_from_agent_root, run_migrations,
};
use serde_json::Value;

fn fixture() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_migrations.json");
    let text = std::fs::read_to_string(&path)
        .expect("regenerate with tools/suites/coding_agent_migrations.mjs");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A directory under the system temp dir, removed on drop.
struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(name: &str) -> Self {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "dpi-migrations-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&path).expect("temp root");
        Self { path }
    }

    fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }

    /// Write a fixture file, creating parents.
    fn put(&self, relative: &str, content: &str) {
        let path = self.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(path, content).expect("write fixture file");
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Every file under `dir`, relative to `dir`, sorted, with text and mode.
fn snapshot(dir: &Path) -> Vec<(String, String, u32)> {
    let mut out = Vec::new();
    collect(dir, dir, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, String, u32)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            collect(root, &path, out);
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&path)
                .map(|meta| meta.permissions().mode() & 0o777)
                .unwrap_or(0)
        };
        #[cfg(not(unix))]
        let mode = 0;
        out.push((relative, text, mode));
    }
}

/// The tree the fixture recorded for one member.
fn expected_tree(case: &Value, key: &str) -> Vec<(String, String, u32)> {
    let mut out: Vec<(String, String, u32)> = case[key]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .map(|entry| {
                    let path = entry["path"].as_str().unwrap_or_default().to_owned();
                    let text = entry["text"].as_str().unwrap_or_default().to_owned();
                    let mode = entry["mode"].as_u64().unwrap_or(0) as u32;
                    (path, text, mode)
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The tree under `dir`, relative to `root`, as the fixture records it (`agent/...`).
fn ported_tree(root: &Path, dir: &str) -> Vec<(String, String, u32)> {
    snapshot(&root.join(dir))
        .into_iter()
        .map(|(path, text, mode)| (format!("{dir}/{path}"), text, mode))
        .collect()
}

fn compare(name: &str, actual: &[(String, String, u32)], expected: &[(String, String, u32)]) {
    let actual_paths: Vec<&str> = actual.iter().map(|entry| entry.0.as_str()).collect();
    let expected_paths: Vec<&str> = expected.iter().map(|entry| entry.0.as_str()).collect();
    assert_eq!(
        actual_paths, expected_paths,
        "{name}: the files left behind differ"
    );
    for (actual, expected) in actual.iter().zip(expected) {
        assert_eq!(actual.1, expected.1, "{name}: contents of {}", expected.0);
        #[cfg(unix)]
        assert_eq!(
            actual.2, expected.2,
            "{name}: mode of {} ({:o} vs {:o})",
            expected.0, actual.2, expected.2
        );
    }
}

/// Build a case's starting tree from the fixture's recorded inputs: the original's `build` writes
/// files, which the suite does not record separately, so the Rust side recreates them from the same
/// names the fixture's post-state names imply.
fn build_case(root: &TempRoot, name: &str) {
    match name {
        "empty" | "promptsAlreadyPresent" => {}
        "oauthOnly" | "directAuthMigrateIsIdempotent" => {}
        "apiKeysAndOauthConflict" | "authAlreadyPresent" | "malformedFiles" => {}
        "sessionsFromAgentRoot" | "directSessionMigrateIsIdempotent" => {}
        "commandsAndDeprecatedDirs"
        | "toolsToBin"
        | "toolsToBinTargetExists"
        | "keybindingsLegacyNames" => {}
        other => panic!("no tree builder for case {other}"),
    }
    match name {
        "oauthOnly" => {
            root.put(
                "agent/oauth.json",
                "{\n  \"anthropic\": {\n    \"access\": \"a\",\n    \"refresh\": \"r\",\n    \"expires\": 1\n  },\n  \"openai\": {\n    \"access\": \"b\"\n  }\n}",
            );
        }
        "apiKeysAndOauthConflict" => {
            root.put(
                "agent/oauth.json",
                "{\n  \"anthropic\": {\n    \"access\": \"a\"\n  }\n}",
            );
            root.put(
                "agent/settings.json",
                "{\n  \"theme\": \"dark\",\n  \"apiKeys\": {\n    \"anthropic\": \"sk-anthropic\",\n    \"groq\": \"sk-groq\"\n  },\n  \"nested\": {\n    \"keep\": true\n  }\n}",
            );
        }
        "authAlreadyPresent" => {
            root.put(
                "agent/oauth.json",
                "{\n  \"anthropic\": {\n    \"access\": \"a\"\n  }\n}",
            );
            root.put(
                "agent/auth.json",
                "{\n  \"anthropic\": {\n    \"type\": \"api_key\",\n    \"key\": \"existing\"\n  }\n}",
            );
        }
        "malformedFiles" => {
            root.put("agent/oauth.json", "{not json");
            root.put("agent/settings.json", "[]");
        }
        "sessionsFromAgentRoot" => {
            root.put(
                "agent/a.jsonl",
                "{\"type\":\"session\",\"version\":3,\"id\":\"s1\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"/work/alpha\"}\n",
            );
            root.put(
                "agent/b.jsonl",
                "{\"type\":\"session\",\"version\":3,\"id\":\"s2\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"/work/beta\"}\n",
            );
            root.put("agent/not-a-session.jsonl", "{\"type\":\"message\"}\n");
            root.put("agent/blank.jsonl", "\n");
        }
        "directSessionMigrateIsIdempotent" => {
            root.put(
                "agent/c.jsonl",
                "{\"type\":\"session\",\"version\":3,\"id\":\"s1\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"/work/gamma\"}\n",
            );
        }
        "commandsAndDeprecatedDirs" => {
            root.put("agent/commands/one.md", "global command");
            root.put("project/.dpi/commands/two.md", "project command");
            root.put("agent/hooks/h.ts", "hook");
            root.put("agent/tools/fd", "binary");
            root.put("agent/tools/rg", "binary");
            root.put("agent/tools/.DS_Store", "noise");
            root.put("project/.dpi/tools/custom-tool.ts", "custom");
        }
        "toolsToBin" => {
            root.put("agent/tools/fd", "fd-binary");
            root.put("agent/tools/rg.exe", "rg-binary");
            root.put("agent/tools/unrelated", "keep");
        }
        "toolsToBinTargetExists" => {
            root.put("agent/tools/fd", "stale");
            root.put("agent/bin/fd", "current");
        }
        "keybindingsLegacyNames" => {
            root.put(
                "agent/keybindings.json",
                "{\n  \"submit\": \"enter\",\n  \"interrupt\": \"escape\"\n}",
            );
        }
        "promptsAlreadyPresent" => {
            root.put("agent/commands/one.md", "old");
            root.put("agent/prompts/one.md", "new");
        }
        "directAuthMigrateIsIdempotent" => {
            root.put(
                "agent/oauth.json",
                "{\n  \"radius\": {\n    \"access\": \"r\"\n  }\n}",
            );
        }
        _ => {}
    }
}

#[test]
fn migrations_leave_the_same_files_as_the_original() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().expect("cases");
    assert!(cases.len() >= 12, "the fixture lost its cases");

    for case in cases {
        let name = case["name"].as_str().expect("case name");
        let root = TempRoot::new(name);
        build_case(&root, name);

        let info = PackageInfo::defaults();
        // `getAgentDir` reads the environment at the call site, as the original does.
        unsafe_env_set(
            "DPI_CODING_AGENT_DIR",
            &root.join("agent").to_string_lossy(),
        );
        unsafe_env_set("HOME", &root.join("home").to_string_lossy());

        let report: MigrationReport = match name {
            "directAuthMigrateIsIdempotent" => {
                let agent = root.join("agent").to_string_lossy().into_owned();
                let first = migrate_auth_to_auth_json(&agent);
                let second = migrate_auth_to_auth_json(&agent);
                MigrationReport {
                    migrated_auth_providers: first.into_iter().chain(second).collect(),
                    messages: Vec::new(),
                    deprecation_warnings: Vec::new(),
                }
            }
            "directSessionMigrateIsIdempotent" => {
                let agent = root.join("agent").to_string_lossy().into_owned();
                migrate_sessions_from_agent_root(&agent);
                migrate_sessions_from_agent_root(&agent);
                MigrationReport::default()
            }
            _ => run_migrations(&info, &root.join("project").to_string_lossy()),
        };

        let expected_printed: Vec<String> = case["printed"]
            .as_array()
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(|line| line.as_str())
                    .map(|line| line.replace("{root}", &root.path.to_string_lossy()))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            report.messages, expected_printed,
            "{name}: the printed lines differ"
        );

        let expected_providers: Vec<String> = case["authProviders"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            report.migrated_auth_providers, expected_providers,
            "{name}: migrated providers differ"
        );

        let expected_warnings: Vec<String> = case["deprecationWarnings"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            report.deprecation_warnings, expected_warnings,
            "{name}: deprecation warnings differ"
        );

        compare(
            name,
            &ported_tree(&root.path, "agent"),
            &expected_tree(case, "agentTree"),
        );
        compare(
            name,
            &ported_tree(&root.path, "project"),
            &expected_tree(case, "projectTree"),
        );

        unsafe_env_remove("DPI_CODING_AGENT_DIR");
        unsafe_env_remove("HOME");
    }
}

#[test]
fn deprecation_lines_end_with_the_keypress_prompt() {
    let lines = deprecation_warning_lines(&["Global hooks/ directory found.".to_owned()]);
    assert_eq!(lines[0], "Warning: Global hooks/ directory found.");
    assert!(
        lines
            .iter()
            .any(|line| line == "Press any key to continue...")
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("CHANGELOG.md#extensions-migration"))
    );
    assert!(deprecation_warning_lines(&[]).is_empty());
}

/// The test is single-threaded over the process environment by construction: one `#[test]` drives
/// every case and restores the variables, so no other test in this binary observes a temp `HOME`.
fn unsafe_env_remove(key: &str) {
    #[allow(unsafe_code)]
    unsafe {
        std::env::remove_var(key);
    }
}

fn unsafe_env_set(key: &str, value: &str) {
    // `std::env::set_var` is `unsafe` in Rust 2024 because another thread could read the environment
    // concurrently. This binary's only environment reader is the case loop above; the crate itself
    // denies `unsafe`, so the call is isolated in one function with the reason stated.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var(key, value);
    }
}
