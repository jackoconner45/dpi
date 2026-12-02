// The one-time migration from Pi's agent directory into dpi's.
//
// dpi is a port of Pi, so a user who already runs Pi has the configuration they want: settings, the
// model list, credentials, MCP servers, skills, prompt templates, themes, sessions and the tools dpi
// downloads. The first dpi start copies those out of `~/.pi/agent` into `~/.dpi/agent`, so a new
// install does not begin with an empty profile.
//
// What is *not* copied is the extension directory. Pi's extensions are TypeScript modules written for
// a Node runtime (jiti, `node_modules`, `@earendil-works/pi-*` imports); dpi runs JavaScript in
// QuickJS and serves `@dpi/*`, so those files would not load. Copying them would move a broken
// configuration into a fresh home, which is worse than starting without extensions.
//
// The rules, all of them deliberate:
//
//   * It runs once: only while the destination directory does not exist. Later starts do nothing and
//     print nothing, and the destination is never overwritten. The marker the copy writes records
//     what was taken and from where, so a later reader does not have to guess.
//   * The source is read-only. Nothing here writes under `~/.pi`; that checkout keeps working, and a
//     user can keep both agents installed.
//   * A failure copies nothing further but is not fatal. A missing credential file must not stop dpi
//     from starting, so the caller reports what was skipped and continues.

use std::io;
use std::path::{Path, PathBuf};

use crate::config::{PackageInfo, get_agent_dir};

/// The marker the migration writes into the destination, recording that it ran.
pub const MARKER: &str = "migration.json";

/// Regular files a Pi profile carries that dpi reads the same way.
const FILES: &[&str] = &[
    "settings.json",
    "models.json",
    "models-store.json",
    "commandcode-models.json",
    "auth.json",
    "mcp.json",
    "trust.json",
    "AGENTS.md",
];

/// Directories a Pi profile carries that dpi reads the same way.
///
/// `extensions` is deliberately absent: see the module comment. `install`, `npm`, `missions`, `goals`
/// and the log files are Pi's own bookkeeping and mean nothing to dpi.
const DIRECTORIES: &[&str] = &["themes", "tools", "prompts", "skills", "sessions", "bin"];

/// One migration's outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationReport {
    /// The directory copied from.
    pub source: String,
    /// The top-level names copied, in the order [`FILES`] and [`DIRECTORIES`] list them.
    pub copied: Vec<String>,
    /// How many files the copy wrote.
    pub files: usize,
}

/// The Pi agent directory: `PI_CODING_AGENT_DIR` when a user moved it, else `~/.pi/agent`.
#[must_use]
pub fn source_dir() -> Option<PathBuf> {
    if let Ok(value) = std::env::var("PI_CODING_AGENT_DIR") {
        if !value.is_empty() {
            return Some(PathBuf::from(crate::config::expand_tilde_path(&value)));
        }
    }
    crate::config::home_dir().map(|home| PathBuf::from(home).join(".pi").join("agent"))
}

/// The dpi agent directory, honouring `DPI_CODING_AGENT_DIR`.
#[must_use]
pub fn destination_dir() -> PathBuf {
    PathBuf::from(get_agent_dir(&PackageInfo::defaults()))
}

/// Migrates when the destination does not exist yet; `None` when there was nothing to do.
///
/// The process-level entry point: it resolves the two directories, then calls [`migrate`].
#[must_use]
pub fn migrate_from_pi() -> Option<MigrationReport> {
    let source = source_dir()?;
    let destination = destination_dir();
    match migrate(&source, &destination) {
        Ok(report) => report,
        Err(error) => {
            // A boot-time copy must never keep the agent from starting; it says what failed and goes.
            eprintln!(
                "dpi: could not copy the Pi profile from {}: {error}",
                source.display()
            );
            None
        }
    }
}

/// Copies the allow-listed part of `source` into `destination`, unless the destination exists.
///
/// Returns `Ok(None)` when the destination already exists, when the source does not, or when the copy
/// produced nothing. A destination that exists is never written to, even if it is empty: the user may
/// have created it deliberately with `DPI_CODING_AGENT_DIR`.
///
/// # Errors
///
/// The first filesystem error from creating the destination or copying an entry.
pub fn migrate(source: &Path, destination: &Path) -> io::Result<Option<MigrationReport>> {
    if destination.exists() || !source.is_dir() {
        return Ok(None);
    }
    let mut copied = Vec::new();
    let mut files = 0;
    for name in FILES {
        let from = source.join(name);
        if from.is_file() {
            files += copy_file(&from, &destination.join(name))?;
            copied.push((*name).to_owned());
        }
    }
    for name in DIRECTORIES {
        let from = source.join(name);
        if from.is_dir() {
            let root = destination.join(name);
            let written = copy_tree(&from, &root)?;
            files += written;
            // A directory that held only empty subdirectories still counts: the user sees it, and
            // the marker should say it came over.
            copied.push((*name).to_owned());
        }
    }
    if copied.is_empty() {
        return Ok(None);
    }
    write_marker(source, destination, &copied, files)?;
    Ok(Some(MigrationReport {
        source: source.display().to_string(),
        copied,
        files,
    }))
}

/// The notice printed before the first interface frame: what came over, and what did not.
#[must_use]
pub fn notice(report: &MigrationReport) -> String {
    let names = report
        .copied
        .iter()
        .map(|name| name.trim_end_matches('/').to_owned())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "dpi copied your Pi profile from {} to {}.\n\
         Copied: {names} ({files} files).\n\
         Not copied: extensions. Pi's extensions are Node/TypeScript modules; this build runs JavaScript \
         in QuickJS and serves @dpi/* imports, so they would not load. Write or port an extension under \
         ~/.dpi/agent/extensions with `@dpi/*` imports.\n",
        report.source,
        destination_dir().display(),
        files = report.files,
    )
}

/// Whether the first-run notice belongs on this run.
///
/// The notice is for a person watching the terminal: an interactive run. A print, JSON or RPC run's
/// streams belong to whatever launched it, so those stay clean.
#[must_use]
pub fn notice_applies(args: &[String], stdin_is_tty: bool, stdout_is_tty: bool) -> bool {
    if !stdin_is_tty || !stdout_is_tty {
        return false;
    }
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-p" | "--print" => return false,
            "--mode" => {
                if iter
                    .next()
                    .is_some_and(|mode| mode == "json" || mode == "rpc")
                {
                    return false;
                }
            }
            other => {
                if let Some(mode) = other.strip_prefix("--mode=") {
                    if mode == "json" || mode == "rpc" {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// Copies one file, creating its parent directory; returns the number of files written.
fn copy_file(from: &Path, to: &Path) -> io::Result<usize> {
    if to.exists() {
        return Ok(0);
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(from, to)?;
    Ok(1)
}

/// Copies a directory tree, skipping whatever the destination already has.
fn copy_tree(from: &Path, to: &Path) -> io::Result<usize> {
    std::fs::create_dir_all(to)?;
    let mut files = 0;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let path = entry.path();
        let target = to.join(entry.file_name());
        if path.is_dir() {
            files += copy_tree(&path, &target)?;
        } else if path.is_file() {
            files += copy_file(&path, &target)?;
        }
        // A symlink or socket in a profile is not something to carry into a new home.
    }
    Ok(files)
}

/// Records the migration in the destination, in the same JSON shape the rest of the profile uses.
fn write_marker(
    source: &Path,
    destination: &Path,
    copied: &[String],
    files: usize,
) -> io::Result<()> {
    std::fs::create_dir_all(destination)?;
    let entries = copied
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(",");
    let text = format!(
        "{{\n\t\"from\": \"{}\",\n\t\"files\": {files},\n\t\"copied\": [{entries}]\n}}\n",
        escape(source.display().to_string().as_str())
    );
    std::fs::write(destination.join(MARKER), text)
}

/// A JSON string body, escaped the way `JSON.stringify` escapes one.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if control < ' ' => out.push_str(&format!("\\u{:04x}", control as u32)),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notice_names_what_came_over_and_what_did_not() {
        let report = MigrationReport {
            source: "/home/u/.pi/agent".to_owned(),
            copied: vec!["settings.json".to_owned(), "skills".to_owned()],
            files: 4,
        };
        let text = notice(&report);
        assert!(
            text.contains("Copied: settings.json, skills (4 files)."),
            "{text}"
        );
        assert!(text.contains("Not copied: extensions"), "{text}");
    }

    #[test]
    fn the_notice_is_for_an_interactive_run_only() {
        assert!(notice_applies(&[], true, true));
        assert!(!notice_applies(
            &["-p".to_owned(), "hi".to_owned()],
            true,
            true
        ));
        assert!(!notice_applies(
            &["--mode".to_owned(), "json".to_owned()],
            true,
            true
        ));
        assert!(!notice_applies(&["--mode=rpc".to_owned()], true, true));
        assert!(!notice_applies(&[], false, true));
    }
}
