// Reports how the terminal can resume the active session after restart (OSC 7577), ported from
// `modes/interactive/program-resume-reporter.ts`.

use std::time::{SystemTime, UNIX_EPOCH};

use dpi_tui::program_resume::{
    ProgramResumeCommand, ProgramResumeSender, format_program_resume, format_program_resume_clear,
};
use dpi_tui::terminal::Terminal;

/// Sends OSC 7577 program-resume updates when the session resume target changes.
pub struct ProgramResumeReporter {
    token: String,
    reported: Option<ProgramResumeCommand>,
}

impl ProgramResumeReporter {
    /// Creates a reporter for a terminal launch token.
    #[must_use]
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            reported: None,
        }
    }

    /// Report `command` if it changed since the last report.
    pub fn report(&mut self, terminal: &mut dyn Terminal, command: Option<&ProgramResumeCommand>) {
        if command != self.reported.as_ref() {
            self.send(terminal, command);
        }
    }

    /// Report once the session gets a resumable file, doing nothing once one is reported.
    pub fn report_if_none(
        &mut self,
        terminal: &mut dyn Terminal,
        command: Option<&ProgramResumeCommand>,
    ) {
        if self.reported.is_none() {
            self.report(terminal, command);
        }
    }

    /// Re-report the current command even if unchanged (e.g. after returning from suspension).
    pub fn report_again(
        &mut self,
        terminal: &mut dyn Terminal,
        command: Option<&ProgramResumeCommand>,
    ) {
        if command.is_some() || self.reported.is_some() {
            self.send(terminal, command);
        }
    }

    /// Remove the command when the user quits cleanly.
    pub fn clear(&mut self, terminal: &mut dyn Terminal) {
        if self.reported.is_some() {
            self.send(terminal, None);
        }
    }

    fn send(&mut self, terminal: &mut dyn Terminal, command: Option<&ProgramResumeCommand>) {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as f64)
            .unwrap_or(0.0);
        let sender = ProgramResumeSender {
            token: self.token.clone(),
            pid: f64::from(std::process::id()),
            time: now_secs,
        };
        let sequence = command
            .and_then(|cmd| format_program_resume(cmd, &sender))
            .unwrap_or_else(|| format_program_resume_clear(&sender));
        self.reported = command.cloned();
        terminal.write(&sequence);
    }
}

#[cfg(test)]
mod tests {
    use dpi_tui::terminal::VirtualTerminal;

    use super::*;

    #[test]
    fn reports_deduplicates_re_reports_and_clears() {
        let mut terminal = VirtualTerminal::new(80, 24);
        let mut reporter = ProgramResumeReporter::new("secret-token");
        let cmd = ProgramResumeCommand {
            argv: vec![
                "dpi".to_owned(),
                "--session".to_owned(),
                "/tmp/s.jsonl".to_owned(),
            ],
            cwd: Some("/tmp".to_owned()),
        };

        reporter.report_if_none(&mut terminal, Some(&cmd));
        let after_first = terminal.output().len();
        assert!(after_first > 0);

        reporter.report(&mut terminal, Some(&cmd));
        assert_eq!(terminal.output().len(), after_first);

        reporter.report_again(&mut terminal, Some(&cmd));
        assert!(terminal.output().len() > after_first);
        let after_again = terminal.output().len();

        reporter.clear(&mut terminal);
        assert!(terminal.output().len() > after_again);
    }
}
