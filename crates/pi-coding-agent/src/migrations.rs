// `migrations.ts` - the one-time migrations that run once at startup.
//
// Each migration is idempotent and best-effort: a malformed file, a permission error or a name
// collision skips that entry rather than failing startup, which is what the original's bare `catch`
// blocks do. The functions return the lines the original prints instead of printing them, because the
// crate owns no stdout route (see `output_guard.rs`) and a caller that wants colour can restyle a
// plain line; the text is the original's, minus its chalk escapes.

use std::fs;
use std::path::{Path, PathBuf};

use pi_ai_core::json_pretty::to_json_pretty_text;
use pi_ai_core::{JsonObject, JsonValue};
use serde_json::Value as Json;

use crate::config::PackageInfo;
use crate::core::keybindings::migrate_keybindings_config;
use crate::session_manager::default_session_dir_path;
use crate::text::strip_bom;
use crate::utils::paths::{PathInputOptions, PathPlatform, normalize_path, resolve_path};

/// Where the deprecation warnings tell a user to look.
pub const MIGRATION_GUIDE_URL: &str = "https://github.com/earendil-works/pi/blob/main/packages/coding-agent/CHANGELOG.md#extensions-migration";
/// Where the deprecation warnings point for documentation.
pub const EXTENSIONS_DOC_URL: &str =
    "https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/extensions.md";

/// What one startup run of every migration did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Providers whose legacy credential was moved into `auth.json`.
    pub migrated_auth_providers: Vec<String>,
    /// The progress lines the original prints (already formatted, without colour).
    pub messages: Vec<String>,
    /// Deprecated directories that still exist.
    pub deprecation_warnings: Vec<String>,
}

/// Migrate legacy `oauth.json` and `settings.json` `apiKeys` into `auth.json`.
///
/// Returns the providers that were migrated, in the order the legacy files listed them. The original
/// prints nothing here, so neither does this. `auth.json` existing at all means the migration already
/// ran (or the user has written one), so nothing is touched in that case.
#[must_use]
pub fn migrate_auth_to_auth_json(agent_dir: &str) -> Vec<String> {
    let auth_path = join(agent_dir, "auth.json");
    let oauth_path = join(agent_dir, "oauth.json");
    let settings_path = join(agent_dir, "settings.json");

    if exists(&auth_path) {
        return Vec::new();
    }

    let mut migrated = pi_ai_core::JsonObject::new();
    let mut providers: Vec<String> = Vec::new();

    if exists(&oauth_path) {
        if let Ok(text) = fs::read_to_string(&oauth_path) {
            if let Ok(parsed) = JsonValue::parse(strip_bom(&text)) {
                if let Some(object) = parsed.as_object().cloned() {
                    for (provider, credential) in object.iter_in_property_order() {
                        // `{ type: "oauth", ...credential }`: a credential that carries its own
                        // `type` keeps it, because the spread wins over the literal.
                        migrated.insert(provider.to_owned(), with_type(credential, "oauth"));
                        providers.push(provider.to_owned());
                    }
                }
                let _ = fs::rename(&oauth_path, format!("{oauth_path}.migrated"));
            }
        }
    }

    if exists(&settings_path) {
        if let Ok(text) = fs::read_to_string(&settings_path) {
            // Parsed as this workspace's ordered value, not `serde_json`'s: the rewrite below must
            // keep the user's property order, because `JSON.stringify` writes it and `serde_json`'s
            // map would sort it.
            if let Ok(parsed) = JsonValue::parse(strip_bom(&text)) {
                if let Some(mut settings) = parsed.as_object().cloned() {
                    let api_keys = settings
                        .get("apiKeys")
                        .and_then(|value| value.as_object())
                        .cloned();
                    if let Some(api_keys) = api_keys {
                        for (provider, key) in api_keys.iter_in_property_order() {
                            let Some(key) = key.as_str() else { continue };
                            if migrated.get(provider).is_none() {
                                let mut credential = pi_ai_core::JsonObject::new();
                                credential.insert(
                                    "type".to_owned(),
                                    JsonValue::from(Json::String("api_key".to_owned())),
                                );
                                credential.insert(
                                    "key".to_owned(),
                                    JsonValue::from(Json::String(key.to_owned())),
                                );
                                migrated.insert(provider.to_owned(), JsonValue::Object(credential));
                                providers.push(provider.to_owned());
                            }
                        }
                        settings.remove("apiKeys");
                        // `JSON.stringify(settings, null, 2)` leaves no trailing newline.
                        let _ = fs::write(
                            &settings_path,
                            to_json_pretty_text(&JsonValue::Object(settings)),
                        );
                    }
                }
            }
        }
    }

    if !migrated.is_empty() {
        if let Some(parent) = Path::new(&auth_path).parent() {
            let _ = fs::create_dir_all(parent);
        }
        let text = to_json_pretty_text(&JsonValue::Object(migrated.clone()));
        let _ = write_private(&auth_path, &text);
    }

    providers
}

/// Move sessions stranded in the agent root (`~/.pi/agent/*.jsonl`) into their cwd's session
/// directory.
///
/// This repairs a v0.30.0 bug: sessions were written to the agent directory instead of
/// `sessions/<encoded-cwd>/`. Only a file whose first line is a `session` header with a `cwd` is
/// moved, and an existing target is never overwritten.
pub fn migrate_sessions_from_agent_root(agent_dir: &str) {
    let Ok(entries) = fs::read_dir(agent_dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.to_string_lossy().ends_with(".jsonl"))
        .collect();
    if files.is_empty() {
        return;
    }
    files.sort();

    for file in files {
        let Ok(content) = fs::read_to_string(&file) else {
            continue;
        };
        let Some(first_line) = content.split('\n').next() else {
            continue;
        };
        if first_line.trim().is_empty() {
            continue;
        }
        let Ok(header) = serde_json::from_str::<Json>(first_line) else {
            continue;
        };
        let Json::Object(header) = &header else {
            continue;
        };
        if header.get("type").and_then(Json::as_str) != Some("session") {
            continue;
        }
        let Some(cwd) = header.get("cwd").and_then(Json::as_str) else {
            continue;
        };

        let correct_dir = default_session_dir_path(cwd, agent_dir, PathPlatform::Posix);
        let Some(file_name) = Path::new(&file).file_name() else {
            continue;
        };
        let new_path = Path::new(&correct_dir).join(file_name);
        if exists(&new_path.to_string_lossy()) {
            continue;
        }
        let _ = fs::create_dir_all(&correct_dir);
        let _ = fs::rename(&file, &new_path);
    }
}

/// Rename `<base>/commands` to `<base>/prompts` when only the former exists.
///
/// Returns the progress line, or the warning line, exactly as `migrateCommandsToPrompts` decides:
/// a target that already exists is left alone silently, and a failed rename warns rather than
/// aborting startup.
#[must_use]
pub fn migrate_commands_to_prompts(base_dir: &str, label: &str) -> Option<String> {
    let commands_dir = join(base_dir, "commands");
    let prompts_dir = join(base_dir, "prompts");
    if !exists(&commands_dir) || exists(&prompts_dir) {
        return None;
    }
    match fs::rename(&commands_dir, &prompts_dir) {
        Ok(()) => Some(format!("Migrated {label} commands/ → prompts/")),
        Err(error) => Some(format!(
            "Warning: Could not migrate {label} commands/ to prompts/: {}",
            error_message(&error)
        )),
    }
}

/// Rewrite `keybindings.json` with the current key names when any legacy name is present.
pub fn migrate_keybindings_config_file(agent_dir: &str) {
    let config_path = join(agent_dir, "keybindings.json");
    let Ok(text) = fs::read_to_string(&config_path) else {
        return;
    };
    let Ok(parsed) = JsonValue::parse(strip_bom(&text)) else {
        return;
    };
    let Some(object) = parsed.as_object() else {
        return;
    };
    let raw: Vec<(String, JsonValue)> = object
        .iter_in_property_order()
        .map(|(key, value)| (key.to_owned(), value.clone()))
        .collect();
    let migrated = migrate_keybindings_config(&raw);
    if !migrated.migrated {
        return;
    }
    let mut rewritten = pi_ai_core::JsonObject::new();
    for (key, value) in migrated.config {
        rewritten.insert(key, value);
    }
    let text = to_json_pretty_text(&JsonValue::Object(rewritten));
    let _ = fs::write(&config_path, format!("{text}\n"));
}

/// Move the managed `fd`/`rg` binaries from `<agent>/tools` to `<agent>/bin`.
///
/// A binary already present in `bin` wins and the stale copy is deleted; this is the original's
/// "target exists, just delete the old one" branch. Returns the progress line when anything moved.
#[must_use]
pub fn migrate_tools_to_bin(agent_dir: &str, bin_dir: &str) -> Option<String> {
    let tools_dir = join(agent_dir, "tools");
    if !exists(&tools_dir) {
        return None;
    }
    let mut moved_any = false;
    for binary in ["fd", "rg", "fd.exe", "rg.exe"] {
        let old_path = join(&tools_dir, binary);
        if !exists(&old_path) {
            continue;
        }
        let new_path = join(bin_dir, binary);
        if exists(&new_path) {
            let _ = fs::remove_file(&old_path);
            continue;
        }
        let _ = fs::create_dir_all(bin_dir);
        if fs::rename(&old_path, &new_path).is_ok() {
            moved_any = true;
        }
    }
    moved_any.then(|| "Migrated managed binaries tools/ → bin/".to_owned())
}

/// The `hooks/`/`tools/` deprecation checks for one directory.
///
/// `tools/` may legitimately hold the auto-extracted `fd`/`rg` binaries, so only a non-hidden entry
/// that is not one of those counts as a custom tool.
#[must_use]
pub fn check_deprecated_extension_dirs(base_dir: &str, label: &str) -> Vec<String> {
    let hooks_dir = join(base_dir, "hooks");
    let tools_dir = join(base_dir, "tools");
    let mut warnings = Vec::new();
    if exists(&hooks_dir) {
        warnings.push(format!(
            "{label} hooks/ directory found. Hooks have been renamed to extensions."
        ));
    }
    if exists(&tools_dir) {
        if let Ok(entries) = fs::read_dir(&tools_dir) {
            let custom_tools = entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| {
                    let lower = name.to_lowercase();
                    lower != "fd"
                        && lower != "rg"
                        && lower != "fd.exe"
                        && lower != "rg.exe"
                        && !name.starts_with('.')
                })
                .count();
            if custom_tools > 0 {
                warnings.push(format!(
                    "{label} tools/ directory contains custom tools. Custom tools have been merged into extensions."
                ));
            }
        }
    }
    warnings
}

/// Run the extension-system migrations: `commands/` → `prompts/` in both roots, then the
/// deprecation checks.
///
/// Returns the progress lines followed by the warnings, in the original's order (global before
/// project).
#[must_use]
pub fn migrate_extension_system(
    agent_dir: &str,
    cwd: &str,
    config_dir_name: &str,
) -> (Vec<String>, Vec<String>) {
    let project_dir = join(cwd, config_dir_name);
    let mut messages = Vec::new();
    if let Some(line) = migrate_commands_to_prompts(agent_dir, "Global") {
        messages.push(line);
    }
    if let Some(line) = migrate_commands_to_prompts(&project_dir, "Project") {
        messages.push(line);
    }
    let mut warnings = check_deprecated_extension_dirs(agent_dir, "Global");
    warnings.extend(check_deprecated_extension_dirs(&project_dir, "Project"));
    (messages, warnings)
}

/// The exact lines `showDeprecationWarnings` prints for a set of warnings, including the two links
/// and the trailing keypress prompt.
///
/// Waiting for a keypress is the host's job (the crate owns no stdin route), so the caller prints
/// these and then waits however its terminal layer does.
#[must_use]
pub fn deprecation_warning_lines(warnings: &[String]) -> Vec<String> {
    if warnings.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = warnings
        .iter()
        .map(|warning| format!("Warning: {warning}"))
        .collect();
    lines.push(String::new());
    lines.push("Move your extensions to the extensions/ directory.".to_owned());
    lines.push(format!("Migration guide: {MIGRATION_GUIDE_URL}"));
    lines.push(format!("Documentation: {EXTENSIONS_DOC_URL}"));
    lines.push(String::new());
    lines.push("Press any key to continue...".to_owned());
    lines.push(String::new());
    lines
}

/// Run every migration in the original's order and report what happened.
#[must_use]
pub fn run_migrations(info: &PackageInfo, cwd: &str) -> MigrationReport {
    let agent_dir = crate::config::get_agent_dir(info);
    let bin_dir = crate::config::get_bin_dir(info);
    let migrated_auth_providers = migrate_auth_to_auth_json(&agent_dir);
    let mut messages = Vec::new();
    migrate_sessions_from_agent_root(&agent_dir);
    if let Some(line) = migrate_tools_to_bin(&agent_dir, &bin_dir) {
        messages.push(line);
    }
    migrate_keybindings_config_file(&agent_dir);
    let (extension_messages, deprecation_warnings) =
        migrate_extension_system(&agent_dir, cwd, &info.config_dir_name);
    messages.extend(extension_messages);
    MigrationReport {
        migrated_auth_providers,
        messages,
        deprecation_warnings,
    }
}

/// `{ type, ...credential }` for the legacy `oauth.json` shape.
///
/// The literal puts `type` first and the spread can only override its value, never its position, so a
/// credential that carries its own `type` keeps the first slot with the credential's value.
fn with_type(credential: &JsonValue, default_type: &str) -> JsonValue {
    let mut object = JsonObject::new();
    let credential_type = credential
        .get("type")
        .cloned()
        .unwrap_or_else(|| JsonValue::from(Json::String(default_type.to_owned())));
    object.insert("type".to_owned(), credential_type);
    if let Some(members) = credential.as_object() {
        for (key, value) in members.iter_in_property_order() {
            if key != "type" {
                object.insert(key.to_owned(), value.clone());
            }
        }
    }
    JsonValue::Object(object)
}

/// `auth.json` is written with mode `0o600`; the file holds a token.
fn write_private(path: &str, text: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(text.as_bytes())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, text)
    }
}

/// `err instanceof Error ? err.message : err`.
fn error_message(error: &std::io::Error) -> String {
    error.to_string()
}

fn join(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_owned()
    } else {
        format!("{}/{}", base.trim_end_matches(['/', '\\']), name)
    }
}

fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

/// The path a caller should hand `migrate_sessions_from_agent_root` for a cwd, as the original
/// computes it inside the migration.
#[must_use]
pub fn migrated_session_dir(agent_dir: &str, cwd: &str) -> String {
    normalize_path(
        &default_session_dir_path(cwd, agent_dir, PathPlatform::Posix),
        &PathInputOptions::default(),
    )
}

/// Resolve a caller-supplied path the way `resolvePath` does, for callers that pass a CLI argument.
#[must_use]
pub fn resolve_migration_path(path: &str) -> String {
    resolve_path(path, "", &PathInputOptions::default())
}
