// Taking stdout over so a running TUI can print through it, and putting it back.
//
// `core/output-guard.ts` exists for one ordering problem: the interactive mode owns the terminal's
// stdout, and a `!` command or an extension may want to print. The original swaps
// `process.stdout.write` for a function that forwards to stderr, remembers the real writer, and
// offers a queue that writes to the real stdout regardless.
//
// Rust has no writable global of that kind, so the port models the same decision explicitly: a guard
// that routes [`write_stdout`] to either the real stdout or stderr, and [`write_raw_stdout`], which
// always reaches the real stdout regardless of the guard.
//
// ## Why the guard is a value
//
// The original's guard is module state, and its `restoreStdout` is a plain function a caller has to
// remember to call. Holding the guard in a value means the restore happens on `Drop`, so an error path
// cannot leave stdout diverted. It is still shared state for the process, because a terminal is: two
// guards installed at once are a caller bug, and the second one keeps the route the first set.
//
// ## Why the raw write retries
//
// The original retries `ENOBUFS`, `EAGAIN` and `EWOULDBLOCK`, which a terminal can return under a
// burst; without it a chunk is lost. In Rust those are `WouldBlock` and a raw `ENOBUFS`, so the retry
// is the same rule.

use std::io::{self, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long to wait before retrying a write the terminal could not take yet.
pub const RAW_STDOUT_RETRY_DELAY: Duration = Duration::from_millis(10);

/// How many times a blocked write is retried before it is reported as a failure.
///
/// The original retries without a bound. A bound here turns a permanently broken terminal into an
/// error a caller can report instead of a silent spin, which is the one behavioural difference.
pub const RAW_STDOUT_MAX_RETRIES: u32 = 1000;

/// Whether ordinary writes are currently diverted to stderr.
static DIVERTED: AtomicBool = AtomicBool::new(false);

/// Serialises the raw-output queue, so two callers appending do not interleave.
static RAW_STDOUT_QUEUE: Mutex<()> = Mutex::new(());

/// Whether a TUI has taken stdout over, so a plain write goes to stderr.
#[must_use]
pub fn is_stdout_taken_over() -> bool {
    DIVERTED.load(Ordering::Acquire)
}

/// Routes ordinary writes to stderr until the returned guard is dropped.
///
/// The guard puts the previous route back, so nesting two of them restores the route that was in
/// place before the outermost one rather than always restoring stdout.
#[must_use]
pub fn take_over_stdout() -> OutputGuard {
    let previous = DIVERTED.swap(true, Ordering::AcqRel);
    OutputGuard { previous }
}

/// Routes ordinary writes back to stdout, which a caller does when it wants no guard value.
pub fn restore_stdout() {
    DIVERTED.store(false, Ordering::Release);
}

/// Writes through the current route: stderr while a TUI owns stdout, otherwise stdout.
///
/// This is what the original replaces `process.stdout.write` with, and where its code writes without
/// thinking about the guard.
pub fn write_stdout(text: &str) -> io::Result<()> {
    if is_stdout_taken_over() {
        write_raw(io::stderr(), text)
    } else {
        write_raw(io::stdout(), text)
    }
}

/// Writes to the real stdout regardless of the guard.
///
/// The original's `writeRawStdout` also queues behind whatever is in flight, so a caller that writes
/// twice sees its chunks in order; the queue here is a lock over the write itself, which is the same
/// guarantee for a multi-threaded caller and needs no task to hold it.
pub fn write_raw_stdout(text: &str) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let _queue = RAW_STDOUT_QUEUE
        .lock()
        .map_err(|_| io::Error::other("the stdout queue was poisoned by a panic"))?;
    write_raw(io::stdout(), text)
}

/// Waits until every queued raw write has been handed to the terminal.
///
/// `waitForRawStdoutBackpressure`: the original keeps the tail of a promise chain, and this waits for it:
/// await the tail the caller saw, then check whether a write appended another one meanwhile, and repeat
/// until the tail is unchanged. The point is to reach a moment where nothing is in flight, so a delta
/// stream cannot queue unboundedly behind a terminal that is not draining.
///
/// Two things about it are decisions, not details:
///
///   * **It never consults the terminal.** The original does not check `process.stdout.isTTY`; when nothing
///     is queued the wait resolves on the first turn, and that is the whole of its "immediate" case.
///   * **Here it is one lock acquisition.** [`write_raw_stdout`] holds the queue lock for the duration of
///     the write, so the lock *is* the tail: taking it waits for the write in flight, and releasing it
///     leaves the queue empty. A write that starts after this returns is the caller's next event, which is
///     what the original's final tail check allows too.
pub fn wait_for_raw_stdout_backpressure() {
    // An uncontended lock returns at once, which is the original's resolved-tail case; a contended one
    // waits for exactly one chunk, which is what its loop waits for.
    let queue = RAW_STDOUT_QUEUE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    drop(queue);
}

/// Drops the real stdout's buffer, after any queued write has finished.
///
/// The original's `flushRawStdout` waits for the queue and then writes an empty chunk, which forces
/// the stream to drain. Under the queue lock that is a flush.
pub fn flush_raw_stdout() -> io::Result<()> {
    let _queue = RAW_STDOUT_QUEUE
        .lock()
        .map_err(|_| io::Error::other("the stdout queue was poisoned by a panic"))?;
    io::stdout().flush()
}

/// Writes `text` to `writer`, retrying the errors a terminal reports when it is momentarily full.
fn write_raw<W: Write>(mut writer: W, text: &str) -> io::Result<()> {
    let mut attempts: u32 = 0;
    loop {
        match writer
            .write_all(text.as_bytes())
            .and_then(|()| writer.flush())
        {
            Ok(()) => return Ok(()),
            Err(error) if is_retryable(&error) && attempts < RAW_STDOUT_MAX_RETRIES => {
                attempts += 1;
                std::thread::sleep(RAW_STDOUT_RETRY_DELAY);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Whether the error means "the terminal could not take this chunk yet".
fn is_retryable(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::WouldBlock) || error.raw_os_error() == Some(ENOBUFS)
}

/// `ENOBUFS`, which `ErrorKind` has no variant for and a PTY write can return.
///
/// The value is platform-specific and reading it from a header would need a build script. These are
/// the two values the original's targets use; on any other platform the check is `WouldBlock` alone,
/// which is what `write` reports for a full buffer elsewhere.
#[cfg(target_os = "linux")]
const ENOBUFS: i32 = 105;
/// See the Linux constant: macOS and the BSDs number this error differently.
#[cfg(not(target_os = "linux"))]
const ENOBUFS: i32 = 55;

/// The installed guard: restores the previous route when dropped.
#[derive(Debug)]
pub struct OutputGuard {
    previous: bool,
}

impl OutputGuard {
    /// Whether a TUI owns stdout while this guard is alive.
    #[must_use]
    pub fn is_active(&self) -> bool {
        is_stdout_taken_over()
    }
}

impl Drop for OutputGuard {
    /// Puts the route back to what it was before [`take_over_stdout`].
    fn drop(&mut self) {
        DIVERTED.store(self.previous, Ordering::Release);
    }
}
