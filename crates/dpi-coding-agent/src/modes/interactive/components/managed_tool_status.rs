// The managed-tool status lines the interactive startup adds to the transcript.
//
// `showManagedToolStatus` in `interactive-mode.ts` mounts the TUI, then waits for `ensureTool("fd")` and
// `ensureTool("rg")`, and writes each status the two produce into the chat container. The first status
// opens the block with a `Spacer(1)` and that spacer is added once; every status is a single themed line
// with one cell of left padding, a warning prefixed `Warning: ` and painted with the warning colour, and
// anything else painted dim.
//
// This module is that rendering, as components rather than as a mutation of a container, so the startup
// path can build the block before it is added and a test can render it: a status block whose only visible
// line is the original's text is the evidence, not a call count.

use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::component::SharedComponent;
use dpi_tui::components::basic::{Spacer, Text};

use crate::modes::interactive::theme::theme::current_theme;
use crate::utils::tools_manager::{ToolStatus, ToolStatusKind};

/// The components for one batch of managed-tool statuses.
///
/// `started` records whether the block's leading spacer was already added. The caller owns it for the life
/// of the session, because the two `ensureTool` calls report independently and the original adds the spacer
/// only in front of the first of them.
pub fn components(statuses: &[ToolStatus], started: &mut bool) -> Vec<SharedComponent> {
    let theme = current_theme();
    let mut out: Vec<SharedComponent> = Vec::new();
    if !*started && !statuses.is_empty() {
        out.push(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        *started = true;
    }
    for status in statuses {
        let (message, color) = match status.kind {
            ToolStatusKind::Warning => (format!("Warning: {}", status.message), "warning"),
            ToolStatusKind::Info => (status.message.clone(), "dim"),
        };
        out.push(Rc::new(RefCell::new(Text::new(
            theme.fg(color, &message),
            1,
            0,
            None,
        ))) as SharedComponent);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rendered line without its colour codes: the lines are painted with the live theme, and these
    /// assertions are about the text and the leading indent.
    fn plain(line: &str) -> String {
        crate::ansi::strip_ansi(line).trim_end().to_owned()
    }

    #[test]
    fn the_first_warning_is_a_spacer_then_one_indented_warning_line() {
        let mut started = false;
        let components = components(
            &[ToolStatus {
                kind: ToolStatusKind::Warning,
                message: "fd not found. Offline mode enabled, skipping download.".to_owned(),
            }],
            &mut started,
        );
        assert_eq!(components.len(), 2);
        assert!(started);

        let spacer = components[0].borrow().render(80);
        assert!(
            spacer.iter().all(|line| line.trim().is_empty()),
            "{spacer:?}"
        );

        let line = components[1].borrow().render(80);
        assert_eq!(
            plain(&line[0]),
            " Warning: fd not found. Offline mode enabled, skipping download."
        );
    }

    #[test]
    fn a_second_batch_does_not_repeat_the_spacer() {
        let mut started = true;
        let components = components(
            &[ToolStatus {
                kind: ToolStatusKind::Info,
                message: "fd downloaded".to_owned(),
            }],
            &mut started,
        );
        assert_eq!(components.len(), 1);
        assert_eq!(
            plain(&components[0].borrow().render(80)[0]),
            " fd downloaded"
        );
    }

    #[test]
    fn no_statuses_add_nothing() {
        let mut started = false;
        assert!(components(&[], &mut started).is_empty());
        assert!(!started);
    }
}
