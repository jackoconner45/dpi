// Asking one question on the terminal, and telling EOF and Ctrl+C apart from a caller's abort.
//
// `utils/terminal-question.ts`. The original builds a `node:readline` interface over stdin, aborts the
// pending question when *either* the caller's signal or an internal one fires, and reports the
// internal one through `onInterrupt`. The distinction matters: Ctrl+C or EOF in a login prompt should
// end the login, while a caller aborting just this prompt should not.
//
// ## Why the read is a trait
//
// A line editor is the host's: it owns stdin, raw mode and the terminal's size, which this crate does
// not (`#![deny(unsafe_code)]` rules out the termios calls, and `dpi-tui` is the workspace's terminal
// layer). So [`QuestionSource`] is the contract a host terminal implements, and this module carries
// the part that is policy: classify the outcome, run `on_interrupt` for an interrupt and never for a
// caller abort, and always hand the terminal back closed.
//
// `readline.close()` has no port here: the source owns its handle for exactly one question, so the
// close is its own `Drop`.

use std::future::Future;
use std::pin::Pin;

use dpi_ai_core::CancelToken;

/// How a question ended before it answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuestionAnswer {
    /// The line the user typed.
    Line(String),
    /// Ctrl+C or EOF: the terminal went away, which is not the caller's abort.
    Interrupted,
    /// The caller's own signal was cancelled.
    Aborted,
}

/// A boxed future, so the source can be a trait object.
pub type QuestionFuture<'a> = Pin<Box<dyn Future<Output = QuestionAnswer> + Send + 'a>>;

/// One line of terminal input: the object `node:readline`'s `question` is.
///
/// An implementation must answer [`QuestionAnswer::Interrupted`] for Ctrl+C and EOF - the two events
/// the original wires to its internal controller - and [`QuestionAnswer::Aborted`] when `signal` is
/// cancelled. It must leave the terminal usable in either case.
pub trait QuestionSource: Send + Sync {
    /// Asks `message` and reads one line.
    ///
    /// The trait is `Send + Sync` because the login command holds the terminal across an `await` on a
    /// multi-threaded runtime; a host whose readline is neither must keep it behind a handle.
    fn question(&self, message: &str, signal: Option<&CancelToken>) -> QuestionFuture<'_>;
}

/// Why a question did not answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuestionError {
    /// Ctrl+C or EOF ended the prompt. The caller's `onInterrupt` has already run.
    Interrupted,
    /// The caller aborted just this prompt; `onInterrupt` did not run.
    Aborted,
}

impl std::fmt::Display for QuestionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QuestionError::Interrupted => {
                formatter.write_str("the terminal question was interrupted")
            }
            QuestionError::Aborted => formatter.write_str("the terminal question was aborted"),
        }
    }
}

impl std::error::Error for QuestionError {}

/// `questionTerminal`: read one line, running `on_interrupt` for Ctrl+C or EOF and not for an abort.
///
/// The original's `finally` closes the readline interface on every path; a source's `Drop` is that
/// here, which is why the signature takes `&dyn QuestionSource` rather than owning a handle.
pub async fn question_terminal(
    source: &dyn QuestionSource,
    message: &str,
    signal: Option<&CancelToken>,
    on_interrupt: impl FnOnce(),
) -> Result<String, QuestionError> {
    match source.question(message, signal).await {
        QuestionAnswer::Line(line) => Ok(line),
        QuestionAnswer::Interrupted => {
            on_interrupt();
            Err(QuestionError::Interrupted)
        }
        QuestionAnswer::Aborted => Err(QuestionError::Aborted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source that answers from a fixed outcome.
    struct Scripted(QuestionAnswer);

    impl QuestionSource for Scripted {
        fn question(&self, _message: &str, _signal: Option<&CancelToken>) -> QuestionFuture<'_> {
            let answer = self.0.clone();
            Box::pin(async move { answer })
        }
    }

    #[tokio::test]
    async fn an_interrupt_runs_the_callback_and_a_line_does_not() {
        let mut interrupted = false;
        let source = Scripted(QuestionAnswer::Interrupted);
        let result = question_terminal(&source, "name? ", None, || interrupted = true).await;
        assert_eq!(result, Err(QuestionError::Interrupted));
        assert!(interrupted, "Ctrl+C or EOF must run onInterrupt");
    }

    #[tokio::test]
    async fn a_caller_abort_does_not_run_the_callback() {
        let mut interrupted = false;
        let source = Scripted(QuestionAnswer::Aborted);
        let result = question_terminal(&source, "name? ", None, || interrupted = true).await;
        assert_eq!(result, Err(QuestionError::Aborted));
        assert!(!interrupted, "aborting one prompt is not an interrupt");
    }

    #[tokio::test]
    async fn a_line_is_the_answer() {
        let source = Scripted(QuestionAnswer::Line("dpi".to_owned()));
        let answer = question_terminal(&source, "name? ", None, || {}).await;
        assert_eq!(answer, Ok("dpi".to_owned()));
    }
}
