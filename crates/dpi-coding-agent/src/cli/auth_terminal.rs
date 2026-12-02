// The terminal I/O `dpi auth login` runs on: a line question, and a secret read without echo.
//
// `cli/auth-terminal.ts`. [`LoginTerminal`] is the interface the login command talks to; the
// original's `createProcessLoginTerminal` implements it over stdin/stdout. Three details carry real
// decisions:
//
//   * **A prompt rejects on Ctrl+C or EOF but not on the caller's own abort.** That is
//     [`question_terminal`](crate::utils::terminal_question)'s rule, and the login command tells the
//     two apart because one ends the login and the other just retries a field.
//   * **The secret read is raw mode.** Characters are appended, backspace removes the last code
//     point, Enter submits, Ctrl+C interrupts, and a chunk that starts with `ESC` is dropped whole so
//     an arrow key does not type `[A`. Only characters at or above `' '` are appended, which is what
//     keeps a control byte out of the key.
//   * **`interactive` is `stdin && stdout` a terminal**, because a login prompt cannot run from a pipe.
//
// ## Why the secret read is a state machine
//
// A raw terminal is the host's. So the byte-to-key rules are [`SecretInput`], a value that takes
// decoded chunks and answers what they mean, and a host feeds it from whatever reads its terminal.
// The socket the login command holds is still described by [`LoginTerminal`], which a host implements
// once for its terminal and a test implements with a script.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use dpi_ai_core::CancelToken;

use crate::utils::terminal_question::{QuestionError, QuestionSource};

/// The message a login prompt rejects with when the caller cancels it.
pub const LOGIN_CANCELLED: &str = "Login cancelled";

/// What a secret read's input meant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretEvent {
    /// Nothing yet.
    Pending,
    /// Enter was pressed, with everything typed so far.
    Submitted(String),
    /// Ctrl+C was pressed. The original runs the caller's `onInterrupt` and never settles the read,
    /// because the interrupt is expected to end the process; here it is an event the caller sees.
    Interrupted,
}

/// The byte-to-key rules of a secret read: what the terminal's raw mode produces, and what it means.
///
/// The value accumulates; [`SecretInput::push`] answers one chunk. `ESC`-prefixed chunks are dropped
/// whole, which is the original's `chunk.startsWith("\u001b")` test: an arrow key arrives as one
/// sequence, and re-reading its bytes individually would type them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SecretInput {
    value: String,
}

impl SecretInput {
    /// An empty secret.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The characters typed so far.
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }

    /// Feeds one decoded chunk and answers what it meant.
    pub fn push(&mut self, chunk: &str) -> SecretEvent {
        // Ignore escape sequences such as arrow keys, which arrive as one chunk.
        if chunk.starts_with('\u{1b}') {
            return SecretEvent::Pending;
        }
        for character in chunk.chars() {
            match character {
                '\r' | '\n' => return SecretEvent::Submitted(self.value.clone()),
                '\u{3}' => return SecretEvent::Interrupted,
                // Backspace and delete both remove one character. `Array.from(...)` in the original
                // removes one code point, not one UTF-16 unit, which is what `pop` does.
                '\u{7f}' | '\u{8}' => {
                    self.value.pop();
                }
                other if other >= ' ' => self.value.push(other),
                _ => {}
            }
        }
        SecretEvent::Pending
    }
}

/// What the terminal authentication commands write to.
pub trait AuthOutput {
    /// One line of ordinary output.
    fn write(&self, line: &str);
    /// One line of error output.
    fn error(&self, line: &str);
}

/// The future a terminal question answers.
pub type LoginQuestionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, QuestionError>> + Send + 'a>>;

/// The future a secret read answers.
pub type LoginSecretFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, LoginCancelled>> + Send + 'a>>;

/// Why a secret read did not answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginCancelled;

impl LoginCancelled {
    /// The error's name, which is what a caller matches on: the original's `Error`, so a caller
    /// checks the message.
    #[must_use]
    pub fn name(&self) -> &'static str {
        "Error"
    }

    /// The message the original rejects with.
    #[must_use]
    pub fn message(&self) -> &'static str {
        LOGIN_CANCELLED
    }
}

impl std::fmt::Display for LoginCancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for LoginCancelled {}

/// Line-based terminal I/O for `dpi auth login`. Prompts reject when `signal` cancels.
pub trait LoginTerminal: AuthOutput {
    /// Whether stdin and stdout are a terminal; login prompts need one.
    fn interactive(&self) -> bool;

    /// Reads one line, rejecting on Ctrl+C or EOF.
    fn question<'a>(
        &'a self,
        message: &str,
        signal: Option<&'a CancelToken>,
    ) -> LoginQuestionFuture<'a>;

    /// Reads a line without echoing it.
    fn secret<'a>(
        &'a self,
        message: &str,
        signal: Option<&'a CancelToken>,
    ) -> LoginSecretFuture<'a>;

    /// Opens a URL in the browser.
    fn open_url(&self, url: &str);
}

/// The terminal an editor question is asked through, and where a secret read gets its bytes.
pub struct ProcessLoginTerminal {
    questions: Arc<dyn QuestionSource + Send + Sync>,
    secrets: Arc<dyn SecretSource + Send + Sync>,
    interactive: bool,
    on_interrupt: Arc<dyn Fn() + Send + Sync>,
}

impl ProcessLoginTerminal {
    /// The terminal over a host's stdin and stdout.
    #[must_use]
    pub fn new(
        questions: Arc<dyn QuestionSource + Send + Sync>,
        secrets: Arc<dyn SecretSource + Send + Sync>,
        interactive: bool,
        on_interrupt: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            questions,
            secrets,
            interactive,
            on_interrupt,
        }
    }
}

impl AuthOutput for ProcessLoginTerminal {
    fn write(&self, line: &str) {
        let _ = crate::output_guard::write_stdout(&format!("{line}\n"));
    }

    fn error(&self, line: &str) {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "{line}");
    }
}

impl LoginTerminal for ProcessLoginTerminal {
    fn interactive(&self) -> bool {
        self.interactive
    }

    fn question<'a>(
        &'a self,
        message: &str,
        signal: Option<&'a CancelToken>,
    ) -> LoginQuestionFuture<'a> {
        let source = self.questions.clone();
        let on_interrupt = self.on_interrupt.clone();
        // The original's `questionTerminal` promises nothing cancellable without a readline; the
        // future is boxed because the trait is a contract a host implements, not a concrete type.
        let message = message.to_owned();
        let signal = signal.cloned();
        Box::pin(async move {
            crate::utils::terminal_question::question_terminal(
                source.as_ref(),
                &message,
                signal.as_ref(),
                move || on_interrupt(),
            )
            .await
        })
    }

    fn secret<'a>(
        &'a self,
        message: &str,
        signal: Option<&'a CancelToken>,
    ) -> LoginSecretFuture<'a> {
        let source = self.secrets.clone();
        let on_interrupt = self.on_interrupt.clone();
        let message = message.to_owned();
        let signal = signal.cloned();
        Box::pin(async move {
            if signal.as_ref().is_some_and(CancelToken::is_cancelled) {
                return Err(LoginCancelled);
            }
            let _ = crate::output_guard::write_stdout(&message);
            let mut input = SecretInput::new();
            loop {
                if signal.as_ref().is_some_and(CancelToken::is_cancelled) {
                    return Err(LoginCancelled);
                }
                let chunk = source.read_chunk(signal.as_ref()).await;
                match chunk {
                    SecretChunk::Ended => return Err(LoginCancelled),
                    SecretChunk::Text(text) => match input.push(&text) {
                        SecretEvent::Pending => {}
                        SecretEvent::Submitted(value) => {
                            source.finish();
                            let _ = crate::output_guard::write_stdout("\n");
                            return Ok(value);
                        }
                        SecretEvent::Interrupted => {
                            source.finish();
                            let _ = crate::output_guard::write_stdout("\n");
                            on_interrupt();
                            return Err(LoginCancelled);
                        }
                    },
                }
            }
        })
    }

    fn open_url(&self, url: &str) {
        crate::utils::open_browser::open_browser(url);
    }
}

/// One chunk of raw terminal input for a secret read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretChunk {
    /// Decoded text the user typed.
    Text(String),
    /// The input ended, which is EOF.
    Ended,
}

/// Where a secret read gets its bytes: the host's raw terminal mode.
///
/// An implementation must answer [`SecretChunk::Ended`] at EOF and must leave the terminal echoing
/// again on [`SecretSource::finish`], because the original's `setRawMode(false)` is what makes the
/// rest of the login readable.
pub trait SecretSource {
    /// Reads one chunk, or reports that the input ended.
    fn read_chunk<'a>(&'a self, signal: Option<&'a CancelToken>) -> SecretChunkFuture<'a>;

    /// Restores the terminal's echoing.
    fn finish(&self);
}

/// The future [`SecretSource::read_chunk`] answers.
pub type SecretChunkFuture<'a> = Pin<Box<dyn Future<Output = SecretChunk> + Send + 'a>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_characters_accumulate_until_enter() {
        let mut input = SecretInput::new();
        assert_eq!(input.push("ab"), SecretEvent::Pending);
        assert_eq!(input.push("c"), SecretEvent::Pending);
        assert_eq!(input.value(), "abc");
        assert_eq!(input.push("\r"), SecretEvent::Submitted("abc".to_owned()));
    }

    #[test]
    fn a_newline_submits_like_a_carriage_return() {
        let mut input = SecretInput::new();
        assert_eq!(input.push("x\n"), SecretEvent::Submitted("x".to_owned()));
    }

    #[test]
    fn backspace_removes_one_code_point() {
        let mut input = SecretInput::new();
        input.push("aé");
        assert_eq!(input.push("\u{7f}"), SecretEvent::Pending);
        assert_eq!(input.value(), "a");
        // The original's `Array.from` removes a code point, so a two-unit emoji goes in one press.
        input.push("😀");
        input.push("\u{8}");
        assert_eq!(input.value(), "a");
    }

    #[test]
    fn ctrl_c_interrupts() {
        let mut input = SecretInput::new();
        input.push("ab");
        assert_eq!(input.push("\u{3}"), SecretEvent::Interrupted);
    }

    #[test]
    fn an_escape_sequence_is_dropped_whole() {
        let mut input = SecretInput::new();
        input.push("a");
        // One arrow key: `ESC [ C`. None of the bytes may be appended.
        assert_eq!(input.push("\u{1b}[C"), SecretEvent::Pending);
        assert_eq!(input.value(), "a");
    }

    #[test]
    fn control_characters_below_space_are_not_appended() {
        let mut input = SecretInput::new();
        input.push("\u{1}");
        input.push("\u{9}");
        assert_eq!(input.value(), "");
        // A space is the first character the original accepts.
        input.push(" ");
        assert_eq!(input.value(), " ");
    }

    #[test]
    fn a_cancelled_login_reports_the_original_message() {
        assert_eq!(LoginCancelled.to_string(), LOGIN_CANCELLED);
        assert_eq!(LoginCancelled.name(), "Error");
    }
}
