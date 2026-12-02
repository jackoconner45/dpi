// Where a git repository's metadata lives, and the branch its HEAD names.
//
// `core/footer-data-provider.ts` is mostly a watcher: it starts `fs.watch` loops on HEAD and on a
// reftable directory, debounces them, retries a dead watch, and notifies subscribers when the branch
// changes. None of that can exist here - the crate starts no threads and owns no clock - so the
// **host drives** the loop and this module answers the two questions the loop exists to ask:
//
//   * [`find_git_paths`]: from a working directory, where `HEAD` is and where the shared git
//     directory is, handling a worktree (`.git` is a file naming a `gitdir`) as well as a plain
//     repository (`.git` is a directory).
//   * [`resolve_git_branch`]: what branch a `HEAD` file names, `"detached"` for a commit, and `None`
//     when it cannot be read.
//
// The rest is [`FooterDataProvider`], the state the footer reads: the extension status map and the
// available provider count. It is a value rather than a background object, which is what makes the
// "the host drives it" arrangement visible in the type.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;

/// The branch-change subscribers, keyed by a per-provider id so a subscription can remove its own.
type BranchCallbacks = Arc<Mutex<Vec<(u64, Arc<dyn Fn() + Send + Sync>)>>>;

/// Where a repository's git metadata lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitPaths {
    /// The working tree the repository was found from.
    pub repo_dir: PathBuf,
    /// The shared git directory: `.git` for a plain repository, the worktree's git dir otherwise.
    pub common_git_dir: PathBuf,
    /// The `HEAD` file, which is what a branch change rewrites.
    pub head_path: PathBuf,
}

/// `findGitPaths`: the metadata paths by walking up from `cwd`, or `None` when there is no repository.
///
/// The walk stops at the first `.git` that names a readable `HEAD`; a `.git` that does not is not a
/// repository, so the answer is `None` rather than continuing upward. That is the original's rule and
/// it is what keeps a submodule's stray `.git` file from being treated as the outer repository.
#[must_use]
pub fn find_git_paths(cwd: &str) -> Option<GitPaths> {
    let mut dir = PathBuf::from(cwd);
    loop {
        let git_path = dir.join(".git");
        if git_path.exists() {
            match std::fs::symlink_metadata(&git_path) {
                Ok(metadata) if metadata.file_type().is_file() => {
                    let Ok(content) = std::fs::read_to_string(&git_path) else {
                        return None;
                    };
                    let content = content.trim();
                    if let Some(rest) = content.strip_prefix("gitdir: ") {
                        let git_dir = resolve_against(&dir, rest.trim());
                        let head_path = git_dir.join("HEAD");
                        if !head_path.exists() {
                            return None;
                        }
                        // A worktree's git dir names the main repository through `commondir`, so the
                        // reftable directory is found there rather than in the worktree's own dir.
                        let common_dir_path = git_dir.join("commondir");
                        let common_git_dir = match std::fs::read_to_string(&common_dir_path) {
                            Ok(text) => resolve_against(&git_dir, text.trim()),
                            Err(_) => git_dir,
                        };
                        return Some(GitPaths {
                            repo_dir: dir,
                            common_git_dir,
                            head_path,
                        });
                    }
                }
                Ok(_) => {
                    let head_path = git_path.join("HEAD");
                    if !head_path.exists() {
                        return None;
                    }
                    return Some(GitPaths {
                        repo_dir: dir,
                        common_git_dir: git_path,
                        head_path,
                    });
                }
                Err(_) => return None,
            }
        }
        match dir.parent().map(Path::to_path_buf) {
            Some(parent) if parent != dir => dir = parent,
            _ => return None,
        }
    }
}

/// `resolveGitBranchSync`: the branch a `HEAD` file names.
///
/// `HEAD` either names a branch (`ref: refs/heads/<name>`), a commit (a bare hash), or - in a repo a
/// `git` command is refusing to update - `.invalid`, which the original resolves by asking `git`
/// itself. That last case is [`resolve_git_branch_with`]'s job: the command runner is the caller's.
#[must_use]
pub fn resolve_git_branch(git_paths: &GitPaths) -> Option<String> {
    let Ok(content) = std::fs::read_to_string(&git_paths.head_path) else {
        return None;
    };
    let content = content.trim();
    match content.strip_prefix("ref: refs/heads/") {
        // `.invalid` is a repository a `git` command is refusing to update; asking `git` is
        // [`resolve_git_branch_with`]'s job, so the watcher-less answer is a detached head.
        Some(".invalid" | "") => Some("detached".to_owned()),
        Some(branch) => Some(branch.to_owned()),
        None => Some("detached".to_owned()),
    }
}

/// `resolveGitBranchSync` with the `.invalid` case answered by asking `git`.
///
/// `ask_git` runs `git --no-optional-locks symbolic-ref --quiet --short HEAD` in `repo_dir` and
/// returns its trimmed stdout, or `None` when it failed. It is a callback because the port has no
/// opinion on which process API a host uses; [`git_symbolic_ref`] is the answer for a caller that
/// just wants the original's behaviour.
#[must_use]
pub fn resolve_git_branch_with(
    git_paths: &GitPaths,
    ask_git: impl FnOnce(&Path) -> Option<String>,
) -> Option<String> {
    let Ok(content) = std::fs::read_to_string(&git_paths.head_path) else {
        return None;
    };
    let content = content.trim();
    match content.strip_prefix("ref: refs/heads/") {
        Some(".invalid") => Some(
            ask_git(&git_paths.repo_dir)
                .filter(|branch| !branch.is_empty())
                .unwrap_or_else(|| "detached".to_owned()),
        ),
        Some(branch) => Some(branch.to_owned()),
        None => Some("detached".to_owned()),
    }
}

/// The `git symbolic-ref --short HEAD` answer: the branch, or `None` on a detached HEAD.
///
/// This is the process call `footer-data-provider.ts` makes; the arguments are the original's, and the
/// `--no-optional-locks` flag keeps a read from taking a lock another git invocation is waiting on.
#[must_use]
pub fn git_symbolic_ref(repo_dir: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args([
            "--no-optional-locks",
            "symbolic-ref",
            "--quiet",
            "--short",
            "HEAD",
        ])
        .current_dir(repo_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!branch.is_empty()).then_some(branch)
}

/// `isWindowsMountedRepoPath`: whether a repository is a `/mnt/<drive>` Windows mount under WSL.
///
/// The footer polls such a repository rather than watching it, because inotify does not report Windows
/// filesystem changes; [`should_poll_git_head`] is the combined rule.
#[must_use]
pub fn is_windows_mounted_repo_path(repo_dir: &str) -> bool {
    let mut characters = repo_dir.chars();
    if characters.next() != Some('/') {
        return false;
    }
    let letters = characters.by_ref().take(3).collect::<String>();
    if letters != "mnt" {
        return false;
    }
    if characters.next() != Some('/') {
        return false;
    }
    let Some(drive) = characters.next() else {
        return false;
    };
    if !drive.is_ascii_alphabetic() {
        return false;
    }
    matches!(characters.next(), None | Some('/'))
}

/// `shouldPollGitHead`: a WSL session on a Windows-mounted repository.
#[must_use]
pub fn should_poll_git_head(
    repo_dir: &str,
    env: Option<&crate::resolve_config_value::EnvValues>,
) -> bool {
    cfg!(target_os = "linux")
        && crate::utils::wsl::env_marks_wsl(env.unwrap_or(&Default::default()))
        && is_windows_mounted_repo_path(repo_dir)
}

/// The state the footer reads, which the original's `FooterDataProvider` holds.
///
/// Every mutator is `&self` and the type is `Clone`-free on purpose: the host holds one and hands out
/// [`ReadonlyFooterState`] to extensions, exactly as the original hands out a projected type.
pub struct FooterDataProvider {
    cwd: Mutex<String>,
    statuses: Mutex<Vec<(String, String)>>,
    available_provider_count: Mutex<usize>,
    /// Shared with every [`BranchSubscription`], so an unsubscribe reaches the same list.
    branch_change_callbacks: BranchCallbacks,
}

/// The subset of [`FooterDataProvider`] an extension may read.
///
/// The original projects the provider with `Pick<..., "getGitBranch" | ...>`; this is that as a trait,
/// so an extension can be handed a value it cannot write through.
pub trait ReadonlyFooterDataProvider {
    /// The current git branch, `None` outside a repository, or `"detached"`.
    fn get_git_branch(&self) -> Option<String>;
    /// The extension status texts, in insertion order.
    fn get_extension_statuses(&self) -> Vec<(String, String)>;
    /// The number of unique providers with available models.
    fn get_available_provider_count(&self) -> usize;
}

impl FooterDataProvider {
    /// A provider for `cwd`.
    #[must_use]
    pub fn new(cwd: impl Into<String>) -> Self {
        Self {
            cwd: Mutex::new(cwd.into()),
            statuses: Mutex::new(Vec::new()),
            available_provider_count: Mutex::new(0),
            branch_change_callbacks: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// `getGitBranch`: the branch the repository at the current directory is on.
    ///
    /// The original caches the answer and refreshes it from the watcher; a caller here calls this when
    /// it wants the current value, so the cache is the host's business.
    #[must_use]
    pub fn get_git_branch(&self) -> Option<String> {
        let cwd = self.cwd.lock().map(|cwd| cwd.clone()).unwrap_or_default();
        find_git_paths(&cwd).and_then(|paths| resolve_git_branch_with(&paths, git_symbolic_ref))
    }

    /// The extension status texts set with `ctx.ui.setStatus()`.
    #[must_use]
    pub fn get_extension_statuses(&self) -> Vec<(String, String)> {
        self.statuses
            .lock()
            .map(|statuses| statuses.clone())
            .unwrap_or_default()
    }

    /// `setExtensionStatus`: set, or remove with `None`, one status.
    pub fn set_extension_status(&self, key: &str, text: Option<&str>) {
        let Ok(mut statuses) = self.statuses.lock() else {
            return;
        };
        match text {
            None => statuses.retain(|(existing, _)| existing != key),
            // A status keeps its position, as a `Map.set` on a present key does.
            Some(text) => match statuses.iter_mut().find(|(existing, _)| existing == key) {
                Some((_, value)) => *value = text.to_owned(),
                None => statuses.push((key.to_owned(), text.to_owned())),
            },
        }
    }

    /// `clearExtensionStatuses`.
    pub fn clear_extension_statuses(&self) {
        if let Ok(mut statuses) = self.statuses.lock() {
            statuses.clear();
        }
    }

    /// `getAvailableProviderCount`.
    #[must_use]
    pub fn get_available_provider_count(&self) -> usize {
        self.available_provider_count
            .lock()
            .map(|count| *count)
            .unwrap_or(0)
    }

    /// `setAvailableProviderCount`.
    pub fn set_available_provider_count(&self, count: usize) {
        if let Ok(mut available) = self.available_provider_count.lock() {
            *available = count;
        }
    }

    /// `onBranchChange`: subscribe to a branch change, returning the unsubscribe handle.
    ///
    /// The original's watcher calls the subscribers; here the host that drives the watch calls
    /// [`FooterDataProvider::notify_branch_change`], which is why the subscription and the
    /// notification are both public.
    #[must_use]
    pub fn on_branch_change(&self, callback: Arc<dyn Fn() + Send + Sync>) -> BranchSubscription {
        let Ok(mut callbacks) = self.branch_change_callbacks.lock() else {
            return BranchSubscription {
                callbacks: None,
                id: 0,
            };
        };
        let id = callbacks.last().map_or(0, |(existing, _)| existing + 1);
        callbacks.push((id, callback));
        BranchSubscription {
            callbacks: Some(Arc::clone(&self.branch_change_callbacks)),
            id,
        }
    }

    /// Calls every branch-change subscriber, which the host does when its watch sees a change.
    pub fn notify_branch_change(&self) {
        let callbacks = self
            .branch_change_callbacks
            .lock()
            .map(|callbacks| {
                callbacks
                    .iter()
                    .map(|(_, callback)| Arc::clone(callback))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for callback in callbacks {
            callback();
        }
    }

    /// `setCwd`: move the provider to a new directory.
    ///
    /// The original also clears the cached branch and re-arms its watchers; the cache is the host's
    /// here, so this only records the directory and tells the subscribers.
    pub fn set_cwd(&self, cwd: &str) {
        let changed = self
            .cwd
            .lock()
            .map(|mut current| {
                let changed = *current != cwd;
                if changed {
                    *current = cwd.to_owned();
                }
                changed
            })
            .unwrap_or(false);
        if changed {
            self.notify_branch_change();
        }
    }

    /// The current directory.
    #[must_use]
    pub fn cwd(&self) -> String {
        self.cwd.lock().map(|cwd| cwd.clone()).unwrap_or_default()
    }
}

impl ReadonlyFooterDataProvider for FooterDataProvider {
    fn get_git_branch(&self) -> Option<String> {
        FooterDataProvider::get_git_branch(self)
    }

    fn get_extension_statuses(&self) -> Vec<(String, String)> {
        FooterDataProvider::get_extension_statuses(self)
    }

    fn get_available_provider_count(&self) -> usize {
        FooterDataProvider::get_available_provider_count(self)
    }
}

/// The unsubscribe handle [`FooterDataProvider::on_branch_change`] returns.
///
/// The original returns a closure over the set; the same shape is not possible across a trait object,
/// so the handle records its callback's id and removes it on `unsubscribe`.
pub struct BranchSubscription {
    /// The provider's list, shared so the removal reaches the list the provider notifies.
    callbacks: Option<BranchCallbacks>,
    id: u64,
}

impl BranchSubscription {
    /// Removes the subscription, as calling the original's returned function does.
    pub fn unsubscribe(mut self) {
        if let Some(callbacks) = self.callbacks.take() {
            if let Ok(mut callbacks) = callbacks.lock() {
                callbacks.retain(|(id, _)| *id != self.id);
            }
        }
    }
}

/// Resolves `path` against `base` the way `node:path.resolve` does.
fn resolve_against(base: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh scratch directory per test.
    fn scratch(name: &str) -> PathBuf {
        let dir = scratch_base().join("coding-agent-footer").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the temp directory is writable");
        dir
    }

    /// The process's temporary directory, which unit tests have but not as a Cargo variable.
    fn scratch_base() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("dpi-coding-agent-footer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("the temp directory is writable");
        dir
    }

    #[test]
    fn a_plain_repository_is_found_from_a_nested_directory() {
        let root = scratch("plain");
        let git = root.join(".git");
        std::fs::create_dir_all(&git).expect("the .git dir");
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        let nested = root.join("a/b");
        std::fs::create_dir_all(&nested).expect("a nested dir");

        let paths = find_git_paths(&nested.to_string_lossy()).expect("a repository");
        assert_eq!(paths.repo_dir, root);
        assert_eq!(paths.common_git_dir, git);
        assert_eq!(resolve_git_branch(&paths), Some("main".to_owned()));
    }

    #[test]
    fn a_worktree_git_file_names_its_git_dir_and_common_dir() {
        let root = scratch("worktree");
        let worktree = root.join("wt");
        std::fs::create_dir_all(&worktree).expect("the worktree");
        let common = root.join("main/.git");
        std::fs::create_dir_all(&common).expect("the common git dir");
        std::fs::write(common.join("HEAD"), "ref: refs/heads/feature\n").expect("HEAD");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", common.display()),
        )
        .expect("the .git file");
        std::fs::write(common.join("commondir"), "..\n").expect("commondir");

        let paths = find_git_paths(&worktree.to_string_lossy()).expect("a repository");
        assert_eq!(paths.repo_dir, worktree);
        assert_eq!(paths.common_git_dir, root.join("main"));
        assert_eq!(resolve_git_branch(&paths), Some("feature".to_owned()));
    }

    #[test]
    fn a_bare_hash_head_is_detached() {
        let root = scratch("detached");
        let git = root.join(".git");
        std::fs::create_dir_all(&git).expect("the .git dir");
        std::fs::write(git.join("HEAD"), "0f1e2d3c4b5a69788796a5b4c3d2e1f0\n").expect("HEAD");
        let paths = find_git_paths(&root.to_string_lossy()).expect("a repository");
        assert_eq!(resolve_git_branch(&paths), Some("detached".to_owned()));
    }

    #[test]
    fn the_invalid_branch_asks_git_and_falls_back_to_detached() {
        let root = scratch("invalid");
        let git = root.join(".git");
        std::fs::create_dir_all(&git).expect("the .git dir");
        std::fs::write(git.join("HEAD"), "ref: refs/heads/.invalid\n").expect("HEAD");
        let paths = find_git_paths(&root.to_string_lossy()).expect("a repository");
        assert_eq!(
            resolve_git_branch_with(&paths, |_| Some("recovered".to_owned())),
            Some("recovered".to_owned())
        );
        assert_eq!(
            resolve_git_branch_with(&paths, |_| None),
            Some("detached".to_owned())
        );
    }

    #[test]
    fn a_directory_without_git_has_no_paths() {
        let root = scratch("none");
        assert_eq!(find_git_paths(&root.to_string_lossy()), None);
    }

    #[test]
    fn statuses_set_replace_and_remove_by_key() {
        let provider = FooterDataProvider::new(".");
        provider.set_extension_status("a", Some("one"));
        provider.set_extension_status("b", Some("two"));
        provider.set_extension_status("a", Some("uno"));
        assert_eq!(
            provider.get_extension_statuses(),
            vec![
                ("a".to_owned(), "uno".to_owned()),
                ("b".to_owned(), "two".to_owned())
            ]
        );
        provider.set_extension_status("a", None);
        assert_eq!(
            provider.get_extension_statuses(),
            vec![("b".to_owned(), "two".to_owned())]
        );
        provider.clear_extension_statuses();
        assert!(provider.get_extension_statuses().is_empty());
    }

    #[test]
    fn a_branch_change_notifies_subscribers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let provider = FooterDataProvider::new("/a");
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let subscription = provider.on_branch_change(Arc::new(move || {
            seen.fetch_add(1, Ordering::Relaxed);
        }));
        provider.set_cwd("/b");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // A same-directory set does not notify, which is the original's early return.
        provider.set_cwd("/b");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // Unsubscribing stops the notification, as the original's returned function does.
        subscription.unsubscribe();
        provider.set_cwd("/c");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_windows_mount_path_is_recognised() {
        assert!(is_windows_mounted_repo_path("/mnt/c/Users/x"));
        assert!(is_windows_mounted_repo_path("/mnt/d"));
        assert!(!is_windows_mounted_repo_path("/mnt/cd/x"));
        assert!(!is_windows_mounted_repo_path("/home/u/x"));
        assert!(!is_windows_mounted_repo_path("relative"));
    }
}
