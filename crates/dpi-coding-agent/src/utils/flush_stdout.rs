// Waiting until everything already queued on stdout has been written.
//
// `utils/flush-stdout.ts` exists because `process.exit()` drops queued writes, and the writes that
// matter are the terminal mode resets that stopping a TUI leaves behind (#12133). The original writes
// an empty chunk and waits for its callback, because Node's `drain` only fires after a write filled
// the buffer; the flush is capped at one second so a stalled terminal cannot block exit.
//
// ## What the port changes
//
// Node's write queue is asynchronous; Rust's `stdout` is a line-buffered handle whose `flush` is the
// same operation, and it cannot stall indefinitely in a way a timeout would rescue - a PTY write
// blocks in `write` rather than in `flush`. So [`flush_stdout`] flushes and reports what happened,
// and [`flush_stdout_with_timeout`] bounds the wait for a caller that wants the original's guarantee
// against a wedged terminal. The second one runs the flush on a helper thread, which is why it is a
// separate function rather than the default: the crate starts no threads unless a caller asks.

use std::io;

/// How long the original waits for stdout to drain before giving up.
pub const STDOUT_FLUSH_TIMEOUT_MS: u64 = 1000;

/// `flushStdout`: flush stdout, reporting an I/O error instead of throwing.
pub fn flush_stdout() -> io::Result<()> {
    use std::io::Write;
    io::stdout().flush()
}

/// Flushes stdout, waiting at most `timeout_ms` for it.
///
/// `Ok(())` when the flush finished in time - including when it failed, which is the original's
/// behaviour: a failed write such as `EPIPE` on a closed stdout still resolves the promise. `Err` is
/// only the timeout, so the caller can tell "stdout is gone" from "stdout is stuck".
pub fn flush_stdout_with_timeout(timeout_ms: u64) -> Result<(), FlushTimeout> {
    let (sender, receiver) = std::sync::mpsc::channel();
    // A blocking flush cannot be cancelled; the thread is left writing to a descriptor the process is
    // about to close, which is what `process.exit()` does to the original's queue as well.
    std::thread::spawn(move || {
        let _ = flush_stdout();
        let _ = sender.send(());
    });
    receiver
        .recv_timeout(std::time::Duration::from_millis(timeout_ms))
        .map_err(|_| FlushTimeout)
}

/// Why a flush did not finish in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlushTimeout;

impl std::fmt::Display for FlushTimeout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("stdout did not flush in time")
    }
}

impl std::error::Error for FlushTimeout {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_stdout_flushes() {
        assert!(flush_stdout().is_ok());
        assert_eq!(flush_stdout_with_timeout(STDOUT_FLUSH_TIMEOUT_MS), Ok(()));
    }
}
