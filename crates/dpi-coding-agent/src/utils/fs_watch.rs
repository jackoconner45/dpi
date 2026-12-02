// Watching a filesystem path, with a handler for a watch that dies.
//
// `utils/fs-watch.ts` is the small wrapper `core/footer-data-provider.ts` uses around `node:fs.watch`:
// start watching, attach an `error` handler, and close a watcher without letting a close error escape.
//
// Rust's `std` has no file watcher, and the workspace has no `notify` dependency, so what can be
// ported is the *policy* rather than the mechanism: how long a dead watcher waits before it is retried
// ([`FS_WATCH_RETRY_DELAY_MS`]), and the rule that a failed start calls the same handler a later
// failure does. [`WatcherHost`] is the contract the host implements - an inotify/`ReadDirectoryChanges`
// loop or, in a test, a script.
//
// A caller that only needs "did the file change" can instead poll [`path_revision`], which is the same
// `mtime`/`ctime`/`size` comparison the footer's `watchFile` path uses.

use std::sync::Arc;
use std::time::Duration;

/// How long a watcher that failed waits before it is set up again.
pub const FS_WATCH_RETRY_DELAY_MS: u64 = 5000;

/// Why a watch could not be started or stopped running.
///
/// The original discards the value; it exists here because a host needs to report what went wrong, and
/// the footer's handler treats every variant the same way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchError {
    /// The message a host gives, which the original would have put on the `Error`.
    pub message: String,
}

impl WatchError {
    /// An error carrying `message`.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for WatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for WatchError {}

/// The watcher a host hands back: stopping it must be infallible in the sense the original relies on.
///
/// `closeWatcher` swallows a close error, so [`close_watcher`] does too.
pub trait Watcher {
    /// Stops watching. Calling it twice is a no-op.
    fn close(&mut self) -> Result<(), WatchError>;

    /// Whether the watcher is still alive, which is what decides a retry.
    fn is_active(&self) -> bool;
}

/// The host's watcher factory, the object `node:fs.watch` is.
pub trait WatcherHost {
    /// Starts watching `path`, calling `listener` on a change and `on_error` when the watch dies.
    ///
    /// `on_error` is a shared handle rather than a value because the host keeps it for the watch's
    /// whole life while this module may still need it for a failed start.
    fn watch(
        &self,
        path: &str,
        listener: Box<dyn FnMut() + Send>,
        on_error: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn Watcher>, WatchError>;
}

/// `closeWatcher`: stop a watcher, ignoring both an absent one and a close error.
pub fn close_watcher(watcher: Option<&mut Box<dyn Watcher>>) {
    if let Some(watcher) = watcher {
        let _ = watcher.close();
    }
}

/// `watchWithErrorHandler`: start watching, and report a failed start through `on_error`.
///
/// The original attaches `on_error` to the watcher's `error` event and returns `null` when `watch`
/// throws. The host does both here, because it owns the event loop; a start failure is reported the
/// same way so the caller has one failure path.
pub fn watch_with_error_handler(
    host: &dyn WatcherHost,
    path: &str,
    listener: Box<dyn FnMut() + Send>,
    on_error: Arc<dyn Fn() + Send + Sync>,
) -> Option<Box<dyn Watcher>> {
    match host.watch(path, listener, on_error.clone()) {
        Ok(watcher) => Some(watcher),
        Err(_) => {
            on_error();
            None
        }
    }
}

/// The revision a `watchFile` poll compares: `mtime`, `ctime` and size, or `None` when unreadable.
///
/// `core/footer-data-provider.ts` starts a poll loop *and* a watch, because a watch on a file stops
/// working when git replaces it by rename; this is what the poll reads.
#[must_use]
pub fn path_revision(path: &str) -> Option<PathRevision> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(PathRevision {
        modified_ns: modified_nanos(&metadata),
        changed_ns: changed_nanos(&metadata),
        size: metadata.len(),
    })
}

/// What a `watchFile` poll compares, in the original's three fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathRevision {
    /// `mtimeMs` in nanoseconds.
    pub modified_ns: u128,
    /// `ctimeMs` in nanoseconds, or the modification time where the platform has no ctime.
    pub changed_ns: u128,
    /// The size in bytes.
    pub size: u64,
}

impl PathRevision {
    /// Whether a poll sees this as a change against `previous`.
    #[must_use]
    pub fn differs_from(&self, previous: &Self) -> bool {
        self.modified_ns != previous.modified_ns
            || self.changed_ns != previous.changed_ns
            || self.size != previous.size
    }
}

/// The modification time in nanoseconds since the epoch.
fn modified_nanos(metadata: &std::fs::Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos())
}

/// The status-change time in nanoseconds, which only Unix exposes.
fn changed_nanos(metadata: &std::fs::Metadata) -> u128 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (metadata.ctime() as i128 * 1_000_000_000 + metadata.ctime_nsec() as i128).max(0) as u128
    }
    #[cfg(not(unix))]
    {
        modified_nanos(metadata)
    }
}

/// The retry delay as a `Duration`.
#[must_use]
pub fn fs_watch_retry_delay() -> Duration {
    Duration::from_millis(FS_WATCH_RETRY_DELAY_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_retry_delay_is_five_seconds() {
        assert_eq!(fs_watch_retry_delay(), Duration::from_secs(5));
    }

    #[test]
    fn a_missing_path_has_no_revision() {
        assert_eq!(path_revision("/nonexistent/dpi/watch"), None);
    }

    #[test]
    fn a_revision_notices_a_size_or_time_change() {
        let base = PathRevision {
            modified_ns: 1,
            changed_ns: 2,
            size: 3,
        };
        assert!(!base.differs_from(&base));
        assert!(base.differs_from(&PathRevision { size: 4, ..base }));
        assert!(base.differs_from(&PathRevision {
            modified_ns: 9,
            ..base
        }));
    }
}
