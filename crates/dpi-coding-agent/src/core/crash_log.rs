// Crash log persistence and extension stack-trace attribution, ported from `core/crash-log.ts`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{PackageInfo, get_agent_dir};
use crate::core::source_info::{SourceInfo, SourceOrigin, is_synthetic_path};

/// Persistent crash classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrashKind {
    UncaughtException,
    FatalError,
}

/// Persisted crash entry stored in `crashes.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrashRecord {
    /// RFC-3339 / epoch-ms timestamp string.
    pub timestamp: String,
    /// Package version at the time of the crash.
    pub version: String,
    /// Crash kind.
    pub kind: CrashKind,
    /// Human-readable error message.
    pub message: String,
    /// Optional stack trace / panic backtrace.
    pub stack: Option<String>,
    /// Active session JSONL path, if any.
    pub session_file: Option<String>,
    /// Working directory when the crash occurred.
    pub cwd: String,
    /// Whether the crash has already been surfaced to the user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notified: Option<bool>,
}

/// Extension metadata checked against stack traces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionStackMetadata {
    /// Extension display path or source name.
    pub path: String,
    /// Canonical / resolved entry path.
    pub resolved_path: String,
    /// Origin and package root metadata.
    pub source_info: SourceInfo,
}

const MAX_CRASH_RECORDS: usize = 5;
const MAX_AGE_MS: u128 = 7 * 24 * 60 * 60 * 1000;

fn default_crash_log_path() -> PathBuf {
    PathBuf::from(get_agent_dir(&PackageInfo::defaults())).join("crashes.json")
}

/// Read stored crash records from `path` (or the default agent crash log).
#[must_use]
pub fn read_crash_log(path: Option<&Path>) -> Vec<CrashRecord> {
    let target = path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_crash_log_path);
    let Ok(content) = std::fs::read_to_string(target) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<CrashRecord>>(&content).unwrap_or_default()
}

fn write_crash_log(records: &[CrashRecord], path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(records).map_err(std::io::Error::other)?;
    std::fs::write(path, format!("{json}\n"))
}

fn normalize_stack_path(value: &str) -> String {
    value.replace('\\', "/").trim_end_matches('/').to_owned()
}

fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

fn stack_contains_path(stack: &str, target_path: &str, include_descendants: bool) -> bool {
    let target = normalize_stack_path(target_path);
    if target.is_empty() || is_synthetic_path(&target) {
        return false;
    }
    let case_insensitive = is_windows_drive_path(&target);
    let haystack = if case_insensitive {
        stack.to_ascii_lowercase()
    } else {
        stack.to_owned()
    };
    let needle = if case_insensitive {
        target.to_ascii_lowercase()
    } else {
        target
    };
    if include_descendants {
        return haystack.contains(&format!("{needle}/"));
    }

    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(&needle) {
        let idx = offset + rel + needle.len();
        let next = haystack[idx..].chars().next();
        if next.is_none()
            || matches!(next, Some(':' | ')'))
            || next.is_some_and(char::is_whitespace)
        {
            return true;
        }
        offset = idx;
    }
    false
}

/// Find loaded extensions whose files or package roots appear in `stack`.
#[must_use]
pub fn find_extension_stack_matches(
    stack: Option<&str>,
    extensions: &[ExtensionStackMetadata],
) -> Vec<String> {
    let Some(stack) = stack else {
        return Vec::new();
    };
    let normalized_stack = stack
        .lines()
        .skip(1)
        .filter(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("at ") || trimmed.starts_with("at\t")
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replace('\\', "/");

    let mut matches = Vec::new();
    let mut seen = BTreeSet::new();

    for ext in extensions {
        let resolved = normalize_stack_path(&ext.resolved_path);
        let single_file_package = ext.source_info.origin == SourceOrigin::Package
            && !["npm:", "git:", "http://", "https://", "ssh://"]
                .iter()
                .any(|p| ext.source_info.source.starts_with(p))
            && [".js", ".mjs", ".cjs", ".ts", ".mts", ".cts"]
                .iter()
                .any(|suffix| ext.source_info.source.ends_with(suffix));
        let package_root =
            if ext.source_info.origin == SourceOrigin::Package && !single_file_package {
                ext.source_info.base_dir.as_deref()
            } else {
                None
            };
        let directory_entry = [
            "/index.js",
            "/index.mjs",
            "/index.cjs",
            "/index.ts",
            "/index.mts",
            "/index.cts",
        ]
        .iter()
        .any(|suffix| resolved.ends_with(suffix));

        let matched = if let Some(root) = package_root {
            stack_contains_path(&normalized_stack, root, true)
        } else if directory_entry {
            if let Some((parent, _)) = resolved.rsplit_once('/') {
                stack_contains_path(&normalized_stack, parent, true)
            } else {
                stack_contains_path(&normalized_stack, &resolved, false)
            }
        } else {
            stack_contains_path(&normalized_stack, &resolved, false)
        };
        if !matched {
            continue;
        }
        let label = if ext.source_info.origin == SourceOrigin::Package
            && !ext.source_info.source.is_empty()
        {
            ext.source_info.source.clone()
        } else {
            ext.path.clone()
        };
        if seen.insert(label.clone()) {
            matches.push(label);
        }
    }
    matches
}

/// Best-effort persistence for crash telemetry.
pub fn record_crash(
    kind: CrashKind,
    message: impl Into<String>,
    stack: Option<String>,
    session_file: Option<String>,
    cwd: impl Into<String>,
    timestamp_ms: u128,
    path: Option<&Path>,
) -> Option<CrashRecord> {
    let target = path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_crash_log_path);
    let record = CrashRecord {
        timestamp: timestamp_ms.to_string(),
        version: PackageInfo::defaults().version,
        kind,
        message: message.into(),
        stack,
        session_file,
        cwd: cwd.into(),
        notified: None,
    };
    let mut records = read_crash_log(Some(&target));
    records.push(record.clone());
    if records.len() > MAX_CRASH_RECORDS {
        let drop_count = records.len() - MAX_CRASH_RECORDS;
        records.drain(..drop_count);
    }
    write_crash_log(&records, &target).ok()?;
    Some(record)
}

/// Return the newest unnotified crash within `MAX_AGE_MS` and mark pending records notified.
pub fn take_unnotified_crash(path: Option<&Path>, now_ms: u128) -> Option<CrashRecord> {
    let target = path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_crash_log_path);
    let mut records = read_crash_log(Some(&target));
    let crash = records
        .iter()
        .rev()
        .find(|record| {
            !record.notified.unwrap_or(false)
                && record
                    .timestamp
                    .parse::<u128>()
                    .is_ok_and(|ts| now_ms.saturating_sub(ts) <= MAX_AGE_MS)
        })
        .cloned()?;
    for record in &mut records {
        record.notified = Some(true);
    }
    let _ = write_crash_log(&records, &target);
    Some(crash)
}

/// Remove the crash log file best-effort.
pub fn clear_crash_log(path: Option<&Path>) {
    let target = path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_crash_log_path);
    let _ = std::fs::remove_file(target);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::source_info::SourceScope;

    #[test]
    fn matches_extension_file_and_marks_crash_notified() {
        let dir = std::env::temp_dir().join(format!("dpi-crash-log-{}", std::process::id()));
        let log_path = dir.join("crashes.json");
        let _ = std::fs::remove_file(&log_path);

        let rec = record_crash(
            CrashKind::FatalError,
            "boom",
            Some("Error: boom\n    at fn (/tmp/ext/foo.ts:10:2)".to_owned()),
            None,
            "/tmp",
            1_000_000,
            Some(&log_path),
        )
        .expect("saved");
        assert_eq!(rec.message, "boom");

        let meta = vec![ExtensionStackMetadata {
            path: "foo".to_owned(),
            resolved_path: "/tmp/ext/foo.ts".to_owned(),
            source_info: SourceInfo {
                path: "/tmp/ext/foo.ts".to_owned(),
                source: "local".to_owned(),
                scope: SourceScope::User,
                origin: SourceOrigin::TopLevel,
                base_dir: None,
                changelog_path: None,
            },
        }];
        let matched = find_extension_stack_matches(rec.stack.as_deref(), &meta);
        assert_eq!(matched, vec!["foo".to_owned()]);

        let first = take_unnotified_crash(Some(&log_path), 1_000_500);
        assert!(first.is_some());
        let second = take_unnotified_crash(Some(&log_path), 1_000_600);
        assert!(second.is_none());

        clear_crash_log(Some(&log_path));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
