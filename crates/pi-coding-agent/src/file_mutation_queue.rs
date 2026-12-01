// Serialising writes to the same file.
//
// `core/tools/file-mutation-queue.ts`. An edit tool can be called several times for one file in one
// turn, and those calls run concurrently; without this, two edits read the same bytes and the second
// silently drops the first. Operations on different files still run in parallel, so a turn that
// edits ten files is not serialised into ten round trips.
//
// ## The key
//
// The key is the canonical path, so `./a.txt` and `a.txt` are the same queue. When the file does not
// exist yet (a write, or a read that is about to fail) there is no canonical path, and the resolved
// absolute path is the key; the two spellings still agree.
//
// ## The registry
//
// The original keeps a `Map<key, Promise>` chained per key and deletes an entry once its last waiter
// has finished. Here each key owns a `tokio::sync::Mutex`, and the entry is dropped when the map
// holds the last reference to it. Registration is atomic because key resolution is a blocking
// canonicalize: there is no await between reading the map and replacing its entry, which is the
// guarantee the original's `registrationQueue` provides.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use crate::path_utils::resolve_absolute;

/// The queues in flight, one gate per canonical path.
static QUEUES: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Runs `run` with no other operation on the same file in flight.
///
/// Operations on the same file run one at a time in the order they arrive; operations on different
/// files are not ordered against each other. A path that cannot be canonicalised for a reason other
/// than "it is not there" is returned as an error, before `run` starts.
pub async fn with_file_mutation_queue<T, F, Fut>(file_path: &Path, run: F) -> std::io::Result<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    let key = mutation_queue_key(file_path)?;
    let gate = {
        let mut queues = QUEUES
            .lock()
            .expect("the file mutation registry is not poisoned");
        Arc::clone(queues.entry(key.clone()).or_default())
    };

    let guard = gate.lock().await;
    let result = run().await;
    drop(guard);
    drop(gate);

    // The entry is dropped when nothing is queued behind it, so a long run does not accumulate one
    // mutex per file it touched. A waiter that arrived meanwhile holds a reference and keeps it.
    let mut queues = QUEUES
        .lock()
        .expect("the file mutation registry is not poisoned");
    if queues
        .get(&key)
        .is_some_and(|queued| Arc::strong_count(queued) == 1)
    {
        queues.remove(&key);
    }
    Ok(result)
}

/// The key two operations on the same file share: its canonical path, or its resolved path when it
/// does not exist yet.
fn mutation_queue_key(file_path: &Path) -> std::io::Result<PathBuf> {
    let resolved = resolve_absolute(file_path)?;
    match std::fs::canonicalize(&resolved) {
        Ok(canonical) => Ok(canonical),
        Err(error) if is_missing_path_error(&error) => Ok(resolved),
        Err(error) => Err(error),
    }
}

/// Whether a canonicalize failure means the path is simply not there.
///
/// `realpath` reports `ENOENT` for a missing file and `ENOTDIR` for a missing directory in the
/// middle of the path; both mean "no canonical path exists yet", not "this operation cannot run".
fn is_missing_path_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}
