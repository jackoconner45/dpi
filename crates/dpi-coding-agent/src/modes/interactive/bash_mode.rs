// Bash mode: `!command` runs a shell command, `!!command` runs it without adding its output to the
// model's context.
//
// Ported from the bash half of `interactive-mode.ts`. The command itself runs on the agent thread
// (`core::bash_executor`, `SessionCore::record_bash_result`); what lives here is the UI-side half the
// original owns in the same class: the editor border while the text starts with `!`, the running
// component mounted under the editor, its loader frames, the completed component that then moves
// into the transcript, and the cancellation handle Escape aborts. Keeping it out of the driver is
// what lets the driver stay a state machine over input and session events.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use dpi_ai_core::CancelToken;
use dpi_tui::component::SharedComponent;
use dpi_tui::render_handle::RenderHandle;

use crate::modes::interactive::components::bash_execution::{
    BashCompletion, BashExecution, BashStatus,
};
use crate::modes::interactive::theme::theme::Theme;

/// The editor's colour while its text is a bash command, and the default otherwise.
///
/// The original's `updateEditorBorderColor` reads the same setting: the whole editor turns the
/// `bashMode` token so a `!` line is visibly not a prompt. `!!` is a bash command too, so the colour
/// does not distinguish the two - the component's dimmer border does, once it runs.
pub const BASH_MODE_BORDER: &str = "bashMode";

/// The cancellation side of one running command.
///
/// The original creates an `AbortController` on the UI side and hands its `signal` to
/// `executeBash`, which is what Escape aborts. Rust splits the two halves across threads, so this is
/// the one value both share: the agent thread takes [`signal`](Self::signal) as
/// `BashExecutorOptions::signal`, the UI thread calls [`cancel`](Self::cancel) when Escape arrives.
/// Clones share the token, and cancelling twice is a no-op, as `AbortController.abort` is.
///
/// This is the hook the driver needs for an abortable `!command`:
///
///   1. create one per command, before the executor starts (on the thread that sends the work);
///   2. pass `signal()` to the executor instead of `None`;
///   3. carry a clone to the UI thread in the "command started" update, and call `cancel()` from the
///      Escape handler while [`BashExecutionHost::is_active`] is true.
///
/// The child is killed by the executor's own cancellation path (the shell's process group is
/// signalled), which is why no chunk reaches the component after `cancel` returns to the executor.
#[derive(Clone, Default)]
pub struct BashCancellation {
    token: CancelToken,
}

impl BashCancellation {
    /// A fresh, uncancelled handle.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The token the agent thread passes to the bash executor.
    #[must_use]
    pub fn signal(&self) -> CancelToken {
        self.token.clone()
    }

    /// Aborts the running command. Idempotent.
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// Whether the command was aborted.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }
}

/// The completion a cancelled command reports: no exit code and the cancelled flag.
///
/// The original's `executeBash` answers `exitCode: undefined, cancelled: true` for a signal-killed
/// command, which the component renders as `(cancelled)` rather than as an exit status.
#[must_use]
pub fn cancelled_completion() -> BashCompletion {
    BashCompletion {
        cancelled: true,
        ..BashCompletion::default()
    }
}

/// `isBashMode`: the text starts with `!` after leading whitespace.
#[must_use]
pub fn is_bash_mode(text: &str) -> bool {
    text.trim_start().starts_with('!')
}

/// The editor border token for a given text, which is what a border colour change is driven by.
#[must_use]
pub fn editor_border_color(text: &str) -> &'static str {
    if is_bash_mode(text) {
        BASH_MODE_BORDER
    } else {
        // The editor's own default; the driver passes this through to the component.
        "border"
    }
}

/// `!command` and `!!command`: the command text and whether its output stays out of the context.
///
/// The original strips one `!`, then checks for a second. An empty command is not a bash submission
/// at all - the driver treats it as text - which is why `None` is returned for `"!"`.
#[must_use]
pub fn parse(text: &str) -> Option<(String, bool)> {
    let trimmed = text.trim_start();
    let rest = trimmed.strip_prefix('!')?;
    let (command, excluded) = match rest.strip_prefix('!') {
        Some(command) => (command, true),
        None => (rest, false),
    };
    if command.trim().is_empty() {
        return None;
    }
    Some((command.trim().to_owned(), excluded))
}

/// The UI-side state of one bash command.
///
/// The driver owns one of these while a command is pending under the editor. `start` mounts the
/// running component, `append_output` and `tick` keep it live, and `complete` turns it into the
/// finished block the driver moves into the transcript; after that the host is empty again.
pub struct BashExecutionHost {
    component: Option<Rc<RefCell<BashExecution>>>,
    theme: Arc<Theme>,
    output_pad: usize,
    render_handle: Option<RenderHandle>,
}

impl BashExecutionHost {
    /// A host that renders with `theme` and pads output by `output_pad`.
    #[must_use]
    pub fn new(theme: Arc<Theme>, output_pad: usize) -> Self {
        Self {
            component: None,
            theme,
            output_pad,
            render_handle: None,
        }
    }

    /// The same, with the render handle a loader needs to request frames.
    #[must_use]
    pub fn with_render_handle(mut self, render_handle: Option<RenderHandle>) -> Self {
        self.render_handle = render_handle;
        self
    }

    /// Replaces the theme a later command renders with.
    pub fn set_theme(&mut self, theme: Arc<Theme>) {
        self.theme = theme;
    }

    /// Replaces the output padding a later command renders with.
    pub fn set_output_pad(&mut self, output_pad: usize) {
        self.output_pad = output_pad;
    }

    /// Mounts a running command and answers the component to draw under the editor.
    pub fn start(
        &mut self,
        command: &str,
        exclude_from_context: bool,
        now_ms: u64,
    ) -> SharedComponent {
        let mut execution = BashExecution::new(
            command,
            Arc::clone(&self.theme),
            self.render_handle.clone(),
            exclude_from_context,
            self.output_pad,
        );
        execution.start(now_ms);
        let component = Rc::new(RefCell::new(execution));
        self.component = Some(Rc::clone(&component));
        component as SharedComponent
    }

    /// Appends a chunk of the command's output.
    pub fn append_output(&mut self, chunk: &str) {
        if let Some(component) = &self.component {
            component.borrow_mut().append_output(chunk);
        }
    }

    /// Advances the loader by one frame; false when there is nothing running.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        match &self.component {
            Some(component) => {
                component.borrow_mut().tick(now_ms);
                component.borrow().status() == BashStatus::Running
            }
            None => false,
        }
    }

    /// Records how the command ended, which stops the loader and draws the exit status.
    pub fn complete(&mut self, completion: BashCompletion) {
        if let Some(component) = &self.component {
            component.borrow_mut().set_complete(completion);
        }
    }

    /// The component to draw while a command is mounted.
    #[must_use]
    pub fn component(&self) -> Option<SharedComponent> {
        self.component
            .as_ref()
            .map(|component| Rc::clone(component) as SharedComponent)
    }

    /// Takes the finished component so the driver can move it into the transcript.
    pub fn take(&mut self) -> Option<SharedComponent> {
        self.component
            .take()
            .map(|component| component as SharedComponent)
    }

    /// Whether a command is mounted.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.component.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;

    fn theme() -> Arc<Theme> {
        Arc::new(default_theme().clone())
    }

    #[test]
    fn bash_mode_is_leading_whitespace_then_a_bang() {
        assert!(is_bash_mode("!ls"));
        assert!(is_bash_mode("  !!make"));
        assert!(!is_bash_mode("ls"));
        assert!(!is_bash_mode("/help"));
        assert_eq!(editor_border_color("!ls"), BASH_MODE_BORDER);
        assert_eq!(editor_border_color("hello"), "border");
    }

    #[test]
    fn one_bang_keeps_output_and_two_exclude_it() {
        assert_eq!(parse("!ls -la"), Some(("ls -la".to_owned(), false)));
        assert_eq!(parse("!!ls -la"), Some(("ls -la".to_owned(), true)));
        assert_eq!(parse("  !  echo hi  "), Some(("echo hi".to_owned(), false)));
    }

    #[test]
    fn an_empty_or_missing_bang_is_not_a_bash_submission() {
        assert_eq!(parse("!"), None);
        assert_eq!(parse("!!"), None);
        assert_eq!(parse("echo hi"), None);
    }

    #[test]
    fn a_running_command_renders_its_command_line_and_then_its_exit_status() {
        let mut host = BashExecutionHost::new(theme(), 1);
        let component = host.start("echo hi", false, 0);
        let rendered = component.borrow().render(40).join("\n");
        assert!(rendered.contains("echo hi"), "{rendered}");
        assert!(host.is_active());

        host.append_output("hi\n");
        host.complete(BashCompletion {
            exit_code: Some(3),
            ..BashCompletion::default()
        });
        let finished = host.take().expect("a finished component");
        let rendered = finished.borrow().render(40).join("\n");
        assert!(rendered.contains("hi"), "{rendered}");
        assert!(rendered.contains("exit 3"), "{rendered}");
        assert!(!host.is_active());
    }

    #[test]
    fn cancelling_is_shared_and_idempotent() {
        let cancellation = BashCancellation::new();
        let signal = cancellation.signal();
        assert!(!cancellation.is_cancelled());
        assert!(!signal.is_cancelled());

        let escape = cancellation.clone();
        escape.cancel();
        escape.cancel();
        assert!(cancellation.is_cancelled(), "a clone shares the token");
        assert!(signal.is_cancelled());
    }

    #[test]
    fn ticking_without_a_command_is_false() {
        let mut host = BashExecutionHost::new(theme(), 1);
        assert!(!host.tick(10));
        assert!(host.component().is_none());
    }
}
