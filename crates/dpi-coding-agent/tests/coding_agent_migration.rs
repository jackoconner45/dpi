// The first-run migration from Pi's profile: what it takes, what it refuses to take, and that it
// happens once.
//
// Every case drives the library function with two explicit directories, so a test never depends on
// the HOME it runs under or on the other tests in this binary.

use std::path::{Path, PathBuf};

use dpi_coding_agent::migration::{MARKER, migrate, notice};

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "dpi-migration-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("a parent");
    }
    std::fs::write(path, text).expect("a file");
}

/// Every file under `root`, relative, with its bytes; the "did anything touch the source" check.
fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).expect("readable").flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .expect("under the root")
                    .to_string_lossy()
                    .into_owned();
                out.push((relative, std::fs::read(&path).expect("readable")));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// A Pi profile with everything a real one has, including the parts that must not move.
fn pi_profile(root: &Path) {
    for file in [
        "settings.json",
        "models.json",
        "auth.json",
        "mcp.json",
        "trust.json",
        "AGENTS.md",
    ] {
        write(&root.join(file), "{}");
    }
    write(&root.join("skills/review/SKILL.md"), "# review");
    write(&root.join("prompts/fix.md"), "fix it");
    write(&root.join("themes/mine.json"), "{}");
    write(&root.join("sessions/--tmp--/s.jsonl"), "{}\n");
    write(&root.join("bin/fd"), "#!/bin/sh\n");
    write(&root.join("tools/tool.js"), "module.exports = 1;\n");
    // The parts that stay behind.
    write(
        &root.join("extensions/evolving-skills/index.js"),
        "import x from '@earendil-works/pi-ai';\n",
    );
    write(
        &root.join("extensions-backup-ts/old.ts"),
        "export default 1;\n",
    );
    write(&root.join("install/package.json"), "{}");
    write(&root.join("npm/x"), "x");
    write(&root.join("missions/a.json"), "{}");
    write(&root.join("pi-debug.log"), "log");
    write(&root.join("run-history.jsonl"), "{}\n");
}

#[test]
fn no_pi_profile_means_no_migration_and_no_destination() {
    let root = temp("absent");
    let source = root.join("pi-agent");
    let destination = root.join("dpi-agent");
    let report = migrate(&source, &destination).expect("no error");
    assert!(report.is_none(), "nothing to copy");
    assert!(!destination.exists(), "the migration creates nothing");
}

#[test]
fn the_profile_is_copied_without_the_extensions_or_pis_bookkeeping() {
    let root = temp("full");
    let source = root.join("pi-agent");
    let destination = root.join("dpi-agent");
    pi_profile(&source);

    let report = migrate(&source, &destination)
        .expect("no error")
        .expect("a migration");

    assert_eq!(
        report.copied,
        vec![
            "settings.json",
            "models.json",
            "auth.json",
            "mcp.json",
            "trust.json",
            "AGENTS.md",
            "themes",
            "tools",
            "prompts",
            "skills",
            "sessions",
            "bin",
        ]
    );
    assert_eq!(
        report.files, 12,
        "six files at the root and one in each of six directories"
    );
    for copied in [
        "settings.json",
        "auth.json",
        "AGENTS.md",
        "skills/review/SKILL.md",
        "sessions/--tmp--/s.jsonl",
    ] {
        assert!(destination.join(copied).exists(), "{copied} came over");
    }
    for refused in [
        "extensions",
        "extensions-backup-ts",
        "install",
        "npm",
        "missions",
        "pi-debug.log",
    ] {
        assert!(
            !destination.join(refused).exists(),
            "{refused} stayed behind"
        );
    }
    let marker = std::fs::read_to_string(destination.join(MARKER)).expect("the marker");
    assert!(marker.contains(&source.display().to_string()), "{marker}");
    assert!(notice(&report).contains("Not copied: extensions"));
}

#[test]
fn an_existing_destination_is_never_written_to() {
    let root = temp("exists");
    let source = root.join("pi-agent");
    let destination = root.join("dpi-agent");
    pi_profile(&source);
    write(&destination.join("settings.json"), "{\"mine\":true}");

    let report = migrate(&source, &destination).expect("no error");
    assert!(report.is_none(), "an existing home is the user's");
    assert_eq!(
        std::fs::read_to_string(destination.join("settings.json")).expect("kept"),
        "{\"mine\":true}"
    );
    assert!(
        !destination.join("skills").exists(),
        "nothing else was added"
    );
}

#[test]
fn the_pi_directory_is_only_ever_read() {
    let root = temp("readonly");
    let source = root.join("pi-agent");
    let destination = root.join("dpi-agent");
    pi_profile(&source);
    let before = snapshot(&source);

    migrate(&source, &destination)
        .expect("no error")
        .expect("a migration");

    assert_eq!(snapshot(&source), before, "the Pi profile is unchanged");
}

#[test]
fn a_second_start_does_nothing_and_says_nothing() {
    let root = temp("second");
    let source = root.join("pi-agent");
    let destination = root.join("dpi-agent");
    pi_profile(&source);
    assert!(migrate(&source, &destination).expect("no error").is_some());
    assert!(
        migrate(&source, &destination).expect("no error").is_none(),
        "the second start is silent"
    );
}
