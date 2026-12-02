// Reports interactive-mode state to the terminal via OSC 7501 (`ProgramStatus`), ported from
// `modes/interactive/program-status-reporter.ts`.

use std::collections::BTreeMap;

use dpi_agent::{AgentEvent, AgentMessage};
use dpi_ai_core::{Message, StopReason};
use dpi_tui::program_status::{BlockedKind, ProgramState, ProgramStatus};
use dpi_tui::terminal::Terminal;

use crate::config::DEFAULT_APP_NAME;
use crate::core::agent_session::config::CompactionReason;
use crate::core::agent_session::events::AgentSessionEvent;

/// Blocked status attached while a modal dialog awaits user input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockedStatus {
    /// Prompt classification.
    pub kind: BlockedKind,
    /// First-line dialog summary.
    pub message: String,
}

/// Build a [`BlockedStatus`] taking the first line of `title`.
#[must_use]
pub fn dialog_blocked_status(kind: BlockedKind, title: &str) -> BlockedStatus {
    let first = title.lines().next().unwrap_or("");
    BlockedStatus {
        kind,
        message: first.to_owned(),
    }
}

fn first_line(text: Option<&str>) -> String {
    let candidate = text
        .and_then(|s| s.lines().next())
        .map(str::trim)
        .unwrap_or("");
    if candidate.is_empty() {
        "Error".to_owned()
    } else {
        candidate.to_owned()
    }
}

/// Tracks agent/compaction/dialog state and emits deduplicated OSC 7501 reports.
pub struct ProgramStatusReporter {
    app: String,
    run_active: bool,
    compacting: bool,
    run_result: ProgramStatus,
    resting_status: ProgramStatus,
    blocked_order: Vec<String>,
    blocked: BTreeMap<String, BlockedStatus>,
    last_report: Option<ProgramStatus>,
}

impl Default for ProgramStatusReporter {
    fn default() -> Self {
        Self::new(DEFAULT_APP_NAME)
    }
}

impl ProgramStatusReporter {
    /// Creates a reporter tagging reports with `app` (usually `"dpi"`).
    #[must_use]
    pub fn new(app: impl Into<String>) -> Self {
        let app = app.into();
        Self {
            app: app.clone(),
            run_active: false,
            compacting: false,
            run_result: ProgramStatus {
                state: ProgramState::Done,
                app: Some(app.clone()),
                message: None,
            },
            resting_status: ProgramStatus {
                state: ProgramState::Idle,
                app: Some(app),
                message: None,
            },
            blocked_order: Vec::new(),
            blocked: BTreeMap::new(),
            last_report: None,
        }
    }

    /// Update state from a session event and write any changed status to `terminal`.
    pub fn handle_event(
        &mut self,
        event: &AgentSessionEvent,
        terminal: &mut dyn Terminal,
        session_name: Option<&str>,
    ) {
        match event {
            AgentSessionEvent::Agent {
                event: AgentEvent::AgentStart,
                ..
            } => {
                self.run_active = true;
                self.run_result = ProgramStatus {
                    state: ProgramState::Done,
                    app: None,
                    message: None,
                };
            }
            AgentSessionEvent::Agent {
                event: AgentEvent::MessageEnd { message },
                ..
            } => {
                let AgentMessage::Llm(Message::Assistant(assistant)) = message else {
                    return;
                };
                self.run_result = if assistant.stop_reason == StopReason::Error {
                    ProgramStatus {
                        state: ProgramState::Error,
                        app: None,
                        message: Some(first_line(assistant.error_message.as_deref())),
                    }
                } else {
                    ProgramStatus {
                        state: ProgramState::Done,
                        app: None,
                        message: None,
                    }
                };
            }
            AgentSessionEvent::CompactionStart { .. } => {
                self.compacting = true;
            }
            AgentSessionEvent::CompactionEnd {
                reason,
                aborted,
                error_message,
                ..
            } => {
                self.compacting = false;
                if self.run_active {
                    if *aborted {
                        self.run_result = ProgramStatus {
                            state: ProgramState::Idle,
                            app: None,
                            message: None,
                        };
                    } else if let Some(error) = error_message {
                        self.run_result = ProgramStatus {
                            state: ProgramState::Error,
                            app: None,
                            message: Some(first_line(Some(error.as_str()))),
                        };
                    }
                } else if *aborted {
                    self.resting_status = ProgramStatus {
                        state: ProgramState::Idle,
                        app: None,
                        message: None,
                    };
                } else if *reason == CompactionReason::Manual {
                    self.resting_status = if let Some(error) = error_message {
                        ProgramStatus {
                            state: ProgramState::Error,
                            app: None,
                            message: Some(first_line(Some(error.as_str()))),
                        }
                    } else {
                        ProgramStatus {
                            state: ProgramState::Done,
                            app: None,
                            message: None,
                        }
                    };
                }
            }
            AgentSessionEvent::AgentSettled { aborted } => {
                self.run_active = false;
                self.resting_status = if *aborted {
                    ProgramStatus {
                        state: ProgramState::Idle,
                        app: None,
                        message: None,
                    }
                } else {
                    self.run_result.clone()
                };
            }
            AgentSessionEvent::SessionInfoChanged { .. } => {}
            _ => return,
        }
        self.report(terminal, session_name);
    }

    /// Set or clear a blocked dialog source, re-reporting immediately.
    pub fn set_blocked(
        &mut self,
        source: &str,
        status: Option<BlockedStatus>,
        terminal: &mut dyn Terminal,
        session_name: Option<&str>,
    ) {
        self.blocked_order.retain(|existing| existing != source);
        self.blocked.remove(source);
        if let Some(status) = status {
            self.blocked_order.push(source.to_owned());
            self.blocked.insert(source.to_owned(), status);
        }
        self.report(terminal, session_name);
    }

    /// Forget the previous run (e.g. after `/new` or session switch).
    pub fn reset(&mut self, terminal: &mut dyn Terminal, session_name: Option<&str>) {
        self.run_active = false;
        self.compacting = false;
        self.run_result = ProgramStatus {
            state: ProgramState::Done,
            app: None,
            message: None,
        };
        self.resting_status = ProgramStatus {
            state: ProgramState::Idle,
            app: None,
            message: None,
        };
        self.report(terminal, session_name);
    }

    /// Emit the computed status if it differs from the previous report.
    pub fn report(&mut self, terminal: &mut dyn Terminal, session_name: Option<&str>) {
        let mut status = self.current_status(session_name);
        status.app = Some(self.app.clone());
        if self.last_report.as_ref() == Some(&status) {
            return;
        }
        self.last_report = Some(status.clone());
        terminal.set_program_status(status);
    }

    fn current_status(&self, session_name: Option<&str>) -> ProgramStatus {
        if let Some(source) = self.blocked_order.last()
            && let Some(blocked) = self.blocked.get(source)
        {
            return ProgramStatus {
                state: ProgramState::Blocked(Some(blocked.kind)),
                app: None,
                message: Some(blocked.message.clone()),
            };
        }
        if self.compacting {
            return ProgramStatus {
                state: ProgramState::Working,
                app: None,
                message: Some("Compacting context".to_owned()),
            };
        }
        let mut status = if self.run_active {
            ProgramStatus {
                state: ProgramState::Working,
                app: None,
                message: None,
            }
        } else {
            self.resting_status.clone()
        };
        if matches!(status.state, ProgramState::Working | ProgramState::Done) {
            status.message = session_name.map(str::to_owned);
        }
        status
    }
}

#[cfg(test)]
mod tests {
    use dpi_tui::terminal::VirtualTerminal;

    use super::*;

    #[test]
    fn transitions_working_blocked_done_and_deduplicates() {
        let mut terminal = VirtualTerminal::new(80, 24);
        let mut reporter = ProgramStatusReporter::default();

        reporter.handle_event(
            &AgentSessionEvent::Agent {
                event: AgentEvent::AgentStart,
                parent_tool_call_id: None,
            },
            &mut terminal,
            Some("feature work"),
        );
        assert_eq!(
            terminal.program_status().map(|s| s.state),
            Some(ProgramState::Working)
        );

        reporter.set_blocked(
            "login",
            Some(dialog_blocked_status(BlockedKind::Auth, "Log in\nline 2")),
            &mut terminal,
            Some("feature work"),
        );
        let status = terminal.program_status().expect("blocked status");
        assert_eq!(status.state, ProgramState::Blocked(Some(BlockedKind::Auth)));
        assert_eq!(status.message.as_deref(), Some("Log in"));

        reporter.set_blocked("login", None, &mut terminal, Some("feature work"));
        reporter.handle_event(
            &AgentSessionEvent::AgentSettled { aborted: false },
            &mut terminal,
            Some("feature work"),
        );
        assert_eq!(
            terminal.program_status().map(|s| s.state),
            Some(ProgramState::Done)
        );
    }
}
