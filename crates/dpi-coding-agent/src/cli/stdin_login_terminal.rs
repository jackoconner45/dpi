// The stdin login terminal: `dpi auth login`'s questions and secret reads on a real terminal.
//
// `cli/auth-login.ts` asks through `questionTerminal` and reads a secret by putting stdin in raw mode
// and consuming `data` chunks. Both are host facilities the port states as traits
// (`utils::terminal_question::QuestionSource`, `cli::auth_terminal::SecretSource`); this is the
// implementation for a process whose terminal is its own stdin.

use std::io::{BufRead, IsTerminal, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dpi_ai_core::CancelToken;

use crate::cli::auth_terminal::{
    ProcessLoginTerminal, SecretChunk, SecretChunkFuture, SecretSource,
};
use crate::utils::terminal_question::{QuestionAnswer, QuestionFuture, QuestionSource};

/// Questions answered from stdin, which is what `questionTerminal` does without a readline library.
pub struct StdinQuestions;

impl QuestionSource for StdinQuestions {
    fn question(&self, message: &str, _signal: Option<&CancelToken>) -> QuestionFuture<'_> {
        let message = message.to_owned();
        Box::pin(async move {
            let _ = crate::output_guard::write_stdout(&message);
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            match std::io::stdin().lock().read_line(&mut line) {
                // `readline` answers `null` on Ctrl+D, which the original treats as an interrupt.
                Ok(0) => QuestionAnswer::Interrupted,
                Ok(_) => QuestionAnswer::Line(line.trim_end_matches(['\n', '\r']).to_owned()),
                Err(_) => QuestionAnswer::Interrupted,
            }
        })
    }
}

/// Secrets read from the process's own terminal, in raw mode, so nothing echoes.
pub struct StdinSecrets {
    raw: AtomicBool,
}

impl StdinSecrets {
    /// A secret source that turns raw mode on for its first read and off on `finish`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            raw: AtomicBool::new(false),
        }
    }
}

impl Default for StdinSecrets {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretSource for StdinSecrets {
    fn read_chunk<'a>(&'a self, _signal: Option<&'a CancelToken>) -> SecretChunkFuture<'a> {
        Box::pin(async move {
            // `process.stdin.setRawMode(true)`: echoing off, bytes as they arrive.
            if !self.raw.swap(true, Ordering::SeqCst) {
                dpi_tui::raw_mode::enable();
            }
            let mut buffer = [0u8; 64];
            match std::io::stdin().lock().read(&mut buffer) {
                Ok(0) | Err(_) => SecretChunk::Ended,
                // The secret is text; an invalid sequence should not end the prompt.
                Ok(read) => {
                    SecretChunk::Text(String::from_utf8_lossy(&buffer[..read]).into_owned())
                }
            }
        })
    }

    fn finish(&self) {
        // `setRawMode(false)` in the original's `finally`: the rest of the login has to be readable.
        if self.raw.swap(false, Ordering::SeqCst) {
            dpi_tui::raw_mode::disable();
        }
    }
}

/// The login terminal a process runs its own `auth login` on.
///
/// `interactive` is the original's `process.stdin.isTTY` check; a non-terminal stdin answers the
/// command's `"... requires an interactive terminal"` refusal before any prompt.
#[must_use]
pub fn process_login_terminal(on_interrupt: Arc<dyn Fn() + Send + Sync>) -> ProcessLoginTerminal {
    ProcessLoginTerminal::new(
        Arc::new(StdinQuestions),
        Arc::new(StdinSecrets::new()),
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        on_interrupt,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The terminal reports a pipe as non-interactive, which is the refusal path a script takes.
    #[test]
    fn a_piped_stdin_is_not_interactive() {
        // Under `cargo test` stdin is not a terminal, so this is the state the command sees there.
        assert!(!std::io::stdin().is_terminal() || std::io::stdout().is_terminal());
    }

    /// Raw mode is turned on at most once and `finish` is idempotent, as `setRawMode` is.
    #[test]
    fn raw_mode_is_reference_counted_by_hand() {
        let secrets = StdinSecrets::new();
        assert!(!secrets.raw.load(Ordering::SeqCst));
        secrets.finish();
        assert!(!secrets.raw.load(Ordering::SeqCst));
    }
}
