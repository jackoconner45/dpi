// Moving a previous install's loaded native addons out of the way, on Windows only.
//
// `utils/windows-self-update.ts`. On Windows a `.node` addon cannot be deleted or replaced while a
// process has it loaded, so a self-update that replaces `node_modules` would fail on the files a
// previous dpi process still holds. The original's answer is a *quarantine*: walk up from the package
// directory to the nearest `node_modules`, and for each shared object the process has loaded from
// under the package directory, move it into `node_modules/.dpi-native-quarantine/<run>/<relative path>`
// and copy it back, so the old install's file is a fresh copy that can be replaced while the loaded
// handle keeps working from the quarantined one.
//
// ## Why this file is cfg-gated
//
// Only Windows has the problem: on POSIX an open file can be unlinked and replaced freely. So the
// whole module is Windows-only, and the honest non-Windows path is an empty `cfg` branch rather than
// a stub that pretends to walk a package directory.
//
// ## What is not ported
//
// `process.report.getReport().sharedObjects` - the list of loaded shared objects - has no `std`
// counterpart. [`LoadedSharedObjects`] is that list, supplied by the host, which leaves the whole
// traversal, the quarantine root and the move-and-copy rule in this module where they are testable
// on any platform.

use std::path::{Path, PathBuf};

/// The directory a quarantined addon is moved into, under the nearest `node_modules`.
pub const QUARANTINE_DIR_NAME: &str = ".dpi-native-quarantine";

/// The loaded shared objects that are under a package directory, deduplicated.
///
/// This is `process.report.getReport().sharedObjects`'s list filtered to what
/// [`quarantine_windows_native_dependencies`] needs. The caller supplies the raw list; the filter is
/// here because it is the original's and a host should not have to know it.
#[must_use]
pub fn loaded_shared_objects_in_package_dir(
    package_dir: &str,
    shared_objects: &[String],
) -> Vec<PathBuf> {
    let root = normalize_path(package_dir);
    let mut seen: Vec<String> = Vec::new();
    let mut loaded = Vec::new();
    for value in shared_objects {
        let file_path = normalize_path(value);
        let comparison = file_path.to_string_lossy().to_lowercase();
        // The original compares the *lowercased* path against the lowercased package root, which is
        // how it handles Windows' case-insensitive paths.
        let within = crate::utils::paths::is_path_within(
            &root.to_string_lossy(),
            &comparison,
            crate::utils::paths::PathPlatform::Windows,
        );
        if !within || seen.iter().any(|existing| existing == &comparison) {
            continue;
        }
        seen.push(comparison);
        loaded.push(file_path);
    }
    loaded
}

/// The quarantine root: the nearest ancestor `node_modules` plus [`QUARANTINE_DIR_NAME`].
///
/// `None` when no ancestor is named `node_modules`, which is the original's `undefined`.
#[must_use]
pub fn get_quarantine_root(package_dir: &str) -> Option<PathBuf> {
    let mut current = normalize_path(package_dir);
    loop {
        let named_node_modules = current
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("node_modules"));
        if named_node_modules {
            return Some(current.join(QUARANTINE_DIR_NAME));
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return None,
        }
    }
}

/// What one quarantine run did: where it moved what.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuarantineOutcome {
    /// The run's directory under the quarantine root, when anything was quarantined.
    pub run_dir: Option<PathBuf>,
    /// The `(from, to)` pairs that were moved, in the order the original walks them.
    pub moved: Vec<(PathBuf, PathBuf)>,
}

/// `quarantineWindowsNativeDependencies`: move each loaded addon aside and copy it back.
///
/// `run_id` names the run directory, which the original builds from the time, the pid and a UUID.
/// It is a parameter here because the crate's convention is that the host owns the clock and the
/// randomness; a caller passes whatever makes the directory unique.
///
/// On a non-Windows build this is a no-op that reports nothing moved, because the problem it solves
/// does not exist there.
pub fn quarantine_windows_native_dependencies(
    package_dir: &str,
    shared_objects: &[String],
    run_id: &str,
) -> QuarantineOutcome {
    #[cfg(not(windows))]
    {
        let _ = (package_dir, shared_objects, run_id);
        QuarantineOutcome::default()
    }
    #[cfg(windows)]
    {
        let resolved = normalize_path(package_dir);
        let Some(quarantine_root) = get_quarantine_root(&resolved.to_string_lossy()) else {
            return QuarantineOutcome::default();
        };
        let loaded =
            loaded_shared_objects_in_package_dir(&resolved.to_string_lossy(), shared_objects);
        if loaded.is_empty() {
            return QuarantineOutcome::default();
        }
        let run_dir = quarantine_root.join(run_id);
        let mut moved = Vec::new();
        for loaded_file in loaded {
            if !loaded_file.exists() {
                continue;
            }
            let Ok(relative) = loaded_file.strip_prefix(&resolved) else {
                continue;
            };
            let quarantine_path = run_dir.join(relative);
            let Some(parent) = quarantine_path.parent() else {
                continue;
            };
            if std::fs::create_dir_all(parent).is_err() {
                continue;
            }
            // Move first, then copy back: after the rename the old handle refers to the quarantined
            // file, so writing the original path creates a fresh inode the updater can replace.
            if std::fs::rename(&loaded_file, &quarantine_path).is_err() {
                continue;
            }
            if std::fs::copy(&quarantine_path, &loaded_file).is_err() {
                continue;
            }
            moved.push((loaded_file.clone(), quarantine_path));
        }
        QuarantineOutcome {
            run_dir: (!moved.is_empty()).then_some(run_dir),
            moved,
        }
    }
}

/// `cleanupWindowsSelfUpdateQuarantine`: remove a previous run's quarantine, best effort.
///
/// A previous dpi process may still be exiting and holding one of the quarantined addons, so the
/// removal is allowed to fail; the original swallows the same error.
pub fn cleanup_windows_self_update_quarantine(package_dir: &str) {
    #[cfg(not(windows))]
    {
        let _ = package_dir;
    }
    #[cfg(windows)]
    {
        let Some(quarantine_root) = get_quarantine_root(&resolved(package_dir)) else {
            return;
        };
        let _ = std::fs::remove_dir_all(&quarantine_root);
    }
}

/// The normalized package directory, which the original's `toNamespacedPath(resolve(...))` is.
fn normalize_path(package_dir: &str) -> PathBuf {
    let path = Path::new(package_dir);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// A package directory as a string, for the Windows-only call above.
#[cfg(windows)]
fn resolved(package_dir: &str) -> String {
    normalize_path(package_dir).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_quarantine_root_is_the_nearest_node_modules() {
        let root = get_quarantine_root("/home/u/project/node_modules/@dpi/coding-agent").unwrap();
        assert_eq!(
            root,
            Path::new("/home/u/project/node_modules").join(QUARANTINE_DIR_NAME)
        );
    }

    #[test]
    fn a_directory_outside_node_modules_has_no_quarantine_root() {
        assert_eq!(get_quarantine_root("/home/u/project/src"), None);
    }

    #[test]
    fn only_loaded_objects_under_the_package_count_and_duplicates_collapse() {
        let loaded = loaded_shared_objects_in_package_dir(
            "/pkg",
            &[
                "/pkg/a.node".to_owned(),
                "/pkg/A.node".to_owned(),
                "/other/b.node".to_owned(),
            ],
        );
        // The case-insensitive comparison folds the two `a.node` spellings into one.
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0], Path::new("/pkg/a.node"));
    }

    #[test]
    fn a_non_windows_build_moves_nothing() {
        let outcome =
            quarantine_windows_native_dependencies("/pkg", &["/pkg/a.node".to_owned()], "run");
        if cfg!(not(windows)) {
            assert_eq!(outcome, QuarantineOutcome::default());
        }
    }
}
