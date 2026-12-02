// The indicator above the prompt while a turn is in flight, and the empty space when it is not.
//
// `status-indicator.ts` is 123 lines and five states:
//
//   * **working** - a spinner in the accent colour and the turn's message in `muted`.
//   * **retry** - the same, in `warning`, with a countdown that rewrites the message each second.
//   * **compaction** - manual, threshold or overflow, each with its own label.
//   * **branchSummary** - summarising a branch after tree navigation.
//   * **idle** - two blank lines, so the prompt does not jump when a turn starts.
//
// Two methods exist only because of how the interactive mode lays out: `render_in_border` puts the message
// into a box's top border (dropping the leading space and any trailing padding), and
// `render_spinner_in_border` puts just the spinner there. Both come from the original's
// `super.render(width + 2)[1]` trick, which is why the `Loader`'s first line is blank.
//
// The countdown is driven by the host, as elsewhere in this crate: the original's `CountdownTimer` owns a
// `setInterval`, and here [`RetryStatusIndicator::tick`] advances it.

use dpi_tui::component::Component;
use dpi_tui::components::loader::{Loader, LoaderIndicator};
use dpi_tui::components::style::Painter;
use dpi_tui::render_handle::RenderHandle;
use dpi_tui::transform::truncate_to_width;

use crate::modes::interactive::components::keybinding_hints::key_text;

/// Which kind of work the indicator is reporting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusIndicatorKind {
    /// A turn is running.
    Working,
    /// A request failed and will be retried.
    Retry,
    /// The context is being compacted.
    Compaction,
    /// A branch is being summarised.
    BranchSummary,
}

/// The indicator's animation settings, from `WorkingIndicatorOptions`.
///
/// Custom frames are drawn verbatim, without the spinner colour, which is the original's rule: an extension
/// that supplies its own frames has already styled them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkingIndicatorOptions {
    /// Frames to cycle through. An empty list hides the spinner entirely.
    pub frames: Option<Vec<String>>,
    /// The frame interval, in milliseconds.
    pub interval_ms: Option<u64>,
}

impl WorkingIndicatorOptions {
    /// The equivalent `dpi-tui` indicator.
    fn to_indicator(&self) -> Option<LoaderIndicator> {
        if self.frames.is_none() && self.interval_ms.is_none() {
            return None;
        }
        Some(LoaderIndicator {
            frames: self.frames.clone(),
            interval_ms: self.interval_ms,
        })
    }
}

/// A spinner with a message, tagged with what it is reporting.
pub struct StatusIndicator {
    loader: Loader,
    kind: StatusIndicatorKind,
}

impl StatusIndicator {
    /// Builds an indicator. `spinner` and `message` colour the two halves independently.
    pub fn new(
        kind: StatusIndicatorKind,
        render_handle: Option<RenderHandle>,
        spinner: Painter,
        message: Painter,
        text: impl Into<String>,
        options: Option<WorkingIndicatorOptions>,
    ) -> Self {
        Self {
            loader: Loader::new(
                render_handle,
                spinner,
                message,
                text,
                options
                    .as_ref()
                    .and_then(WorkingIndicatorOptions::to_indicator),
            ),
            kind,
        }
    }

    /// Which kind of work this reports.
    #[must_use]
    pub fn kind(&self) -> StatusIndicatorKind {
        self.kind
    }

    /// Replaces the message.
    pub fn set_message(&mut self, message: impl Into<String>) {
        self.loader.set_message(message);
    }

    /// Begins animating from the host's monotonic clock.
    pub fn start(&mut self, now_ms: u64) {
        self.loader.start(now_ms);
    }

    /// Stops animating; the current frame stays drawn.
    pub fn stop(&mut self) {
        self.loader.stop();
    }

    /// Advances the animation if its frame deadline has passed.
    pub fn tick(&mut self, now_ms: u64) {
        self.loader.tick(now_ms);
    }

    /// The message alone, for a box's border.
    ///
    /// The loader's rendered output has a blank first line and the text on the second, padded, with a
    /// leading space from its horizontal padding. This drops the padding so the message can be embedded in
    /// `╭─ ... ─╮` without a gap.
    #[must_use]
    pub fn render_in_border(&self, width: usize) -> String {
        let line = self
            .loader
            .render(width + 2)
            .get(1)
            .cloned()
            .unwrap_or_default();
        // The loader pads with one leading space (its horizontal padding); the border line drops it so the
        // message sits against the frame.
        let trimmed = line.strip_prefix(' ').unwrap_or(&line).trim_end();
        truncate_to_width(trimmed, width, "", false)
    }

    /// The spinner alone, for a box's border.
    #[must_use]
    pub fn render_spinner_in_border(&self, width: usize) -> String {
        truncate_to_width(&self.loader.rendered_indicator(), width, "", false)
    }

    /// Stops the animation, which is what disposal means here: the host owns the timer.
    pub fn dispose(&mut self) {
        self.loader.stop();
    }
}

impl Component for StatusIndicator {
    fn render(&self, width: usize) -> Vec<String> {
        self.loader.render(width)
    }

    fn invalidate(&mut self) {
        self.loader.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// The indicator shown while a turn runs.
pub struct WorkingStatusIndicator;

impl WorkingStatusIndicator {
    /// An indicator with the default accent spinner, unless `color` overrides both halves.
    ///
    /// Named `build` rather than `new` because it returns a `StatusIndicator`, not a `Self`: the wrapper
    /// exists only to supply the working state's defaults.
    #[must_use]
    pub fn build(
        render_handle: Option<RenderHandle>,
        message: impl Into<String>,
        options: Option<WorkingIndicatorOptions>,
        color: Option<Painter>,
    ) -> StatusIndicator {
        let theme = crate::modes::interactive::theme::theme::default_theme();
        let spinner: Painter = match &color {
            Some(painter) => painter.clone(),
            None => std::rc::Rc::new(move |text: &str| theme.fg("accent", text)),
        };
        let message_painter: Painter = match &color {
            Some(painter) => painter.clone(),
            None => std::rc::Rc::new(move |text: &str| theme.fg("muted", text)),
        };
        StatusIndicator::new(
            StatusIndicatorKind::Working,
            render_handle,
            spinner,
            message_painter,
            message,
            options,
        )
    }
}

/// How many retry attempts have been made, and when the next one is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryProgress {
    /// The attempt that just failed, counting from one.
    pub attempt: u32,
    /// The maximum attempts allowed.
    pub max_attempts: u32,
    /// How long until the retry.
    pub delay_ms: u64,
}

/// The indicator shown while waiting to retry, which counts down.
pub struct RetryStatusIndicator {
    /// Shared with the editor's indicator slot: the original's `showStatusIndicator` hands the same
    /// component to the UI and keeps its own reference for the countdown.
    indicator: std::rc::Rc<std::cell::RefCell<StatusIndicator>>,
    progress: RetryProgress,
    remaining_seconds: u64,
    countdown_running: bool,
}

impl RetryStatusIndicator {
    /// An indicator counting down from `progress.delay_ms`.
    #[must_use]
    pub fn new(render_handle: Option<RenderHandle>, progress: RetryProgress) -> Self {
        let theme = crate::modes::interactive::theme::theme::default_theme();
        let spinner: Painter = std::rc::Rc::new(move |text: &str| theme.fg("warning", text));
        let message_painter: Painter = std::rc::Rc::new(move |text: &str| theme.fg("muted", text));
        let remaining_seconds = progress.delay_ms.div_ceil(1000);
        let indicator = StatusIndicator::new(
            StatusIndicatorKind::Retry,
            render_handle,
            spinner,
            message_painter,
            retry_message(progress, remaining_seconds),
            None,
        );
        Self {
            indicator: std::rc::Rc::new(std::cell::RefCell::new(indicator)),
            progress,
            remaining_seconds,
            countdown_running: true,
        }
    }

    /// Advances the countdown one second and rewrites the message.
    ///
    /// Returns whether it is still counting: at zero the message stays on its last value, which is what the
    /// original does when its timer stops. Ticking a finished countdown is a no-op rather than a second
    /// rewrite, so a host that keeps ticking cannot make the text flicker.
    pub fn tick_second(&mut self) -> bool {
        if !self.countdown_running {
            return false;
        }
        self.remaining_seconds = self.remaining_seconds.saturating_sub(1);
        self.indicator
            .borrow_mut()
            .set_message(retry_message(self.progress, self.remaining_seconds));
        if self.remaining_seconds == 0 {
            self.countdown_running = false;
        }
        self.countdown_running
    }

    /// The seconds left on the countdown.
    #[must_use]
    pub fn remaining_seconds(&self) -> u64 {
        self.remaining_seconds
    }

    /// The indicator itself, for the editor's slot and for starting its animation.
    ///
    /// It is shared rather than borrowed: the editor owns the component that draws it while this
    /// keeps the countdown, which is why both sides hold the same `Rc`.
    #[must_use]
    pub fn indicator(&self) -> std::rc::Rc<std::cell::RefCell<StatusIndicator>> {
        std::rc::Rc::clone(&self.indicator)
    }

    /// Stops the countdown and the animation.
    pub fn dispose(&mut self) {
        self.countdown_running = false;
        self.indicator.borrow_mut().dispose();
    }
}

/// The retry message, which names the attempt, the wait, and how to cancel.
fn retry_message(progress: RetryProgress, seconds: u64) -> String {
    format!(
        "Retrying ({}/{}) in {seconds}s... ({} to cancel)",
        progress.attempt,
        progress.max_attempts,
        key_text("app.interrupt"),
    )
}

/// Why the context is being compacted, which decides the label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionStatusReason {
    /// The user asked for it.
    Manual,
    /// The conversation crossed the threshold.
    Threshold,
    /// The provider rejected the request as too long.
    Overflow,
}

/// The indicator shown while the context is compacted.
#[must_use]
pub fn compaction_indicator(
    render_handle: Option<RenderHandle>,
    reason: CompactionStatusReason,
    color: Option<Painter>,
) -> StatusIndicator {
    let theme = crate::modes::interactive::theme::theme::default_theme();
    let cancel_hint = format!("({} to cancel)", key_text("app.interrupt"));
    let label = match reason {
        CompactionStatusReason::Manual => format!("Compacting context... {cancel_hint}"),
        CompactionStatusReason::Threshold => format!("Auto-compacting... {cancel_hint}"),
        CompactionStatusReason::Overflow => {
            format!("Context overflow detected, Auto-compacting... {cancel_hint}")
        }
    };
    let spinner: Painter = match &color {
        Some(painter) => painter.clone(),
        None => std::rc::Rc::new(move |text: &str| theme.fg("accent", text)),
    };
    let message_painter: Painter = match &color {
        Some(painter) => painter.clone(),
        None => std::rc::Rc::new(move |text: &str| theme.fg("muted", text)),
    };
    StatusIndicator::new(
        StatusIndicatorKind::Compaction,
        render_handle,
        spinner,
        message_painter,
        label,
        None,
    )
}

/// The indicator shown while a branch is summarised.
#[must_use]
pub fn branch_summary_indicator(render_handle: Option<RenderHandle>) -> StatusIndicator {
    let theme = crate::modes::interactive::theme::theme::default_theme();
    let spinner: Painter = std::rc::Rc::new(move |text: &str| theme.fg("accent", text));
    let message_painter: Painter = std::rc::Rc::new(move |text: &str| theme.fg("muted", text));
    StatusIndicator::new(
        StatusIndicatorKind::BranchSummary,
        render_handle,
        spinner,
        message_painter,
        format!(
            "Summarizing branch... ({} to cancel)",
            key_text("app.interrupt")
        ),
        None,
    )
}

/// The empty space shown when nothing is running.
///
/// Two blank lines rather than none: an indicator appearing would otherwise push the whole transcript up by
/// two rows and pull it back when it goes.
pub struct IdleStatus;

impl Component for IdleStatus {
    fn render(&self, width: usize) -> Vec<String> {
        let empty = " ".repeat(width);
        vec![empty.clone(), empty]
    }

    fn invalidate(&mut self) {
        // Nothing is cached.
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_tui::component::Component;

    fn plain() -> Painter {
        std::rc::Rc::new(|text: &str| text.to_owned())
    }

    fn indicator(kind: StatusIndicatorKind, message: &str) -> StatusIndicator {
        StatusIndicator::new(kind, None, plain(), plain(), message, None)
    }

    #[test]
    fn an_indicator_renders_a_blank_line_then_its_message() {
        let indicator = indicator(StatusIndicatorKind::Working, "working");
        let lines = indicator.render(40);
        assert_eq!(lines[0], "", "the first line is blank by design");
        assert!(lines[1].contains("working"), "got {:?}", lines[1]);
    }

    #[test]
    fn the_kind_is_reported() {
        assert_eq!(
            indicator(StatusIndicatorKind::BranchSummary, "x").kind(),
            StatusIndicatorKind::BranchSummary
        );
    }

    #[test]
    fn a_message_in_a_border_drops_the_padding_and_fits_the_width() {
        let indicator = indicator(StatusIndicatorKind::Working, "compacting");
        let in_border = indicator.render_in_border(12);
        // The loader's line carries a leading space from its horizontal padding; the border line drops it
        // so the message sits against the frame. The spinner stays, which is what the original's
        // `super.render(width + 2)[1]` keeps.
        assert!(!in_border.starts_with(' '), "the leading space is dropped");
        assert!(!in_border.ends_with(' '), "the trailing padding is trimmed");
        // Measured in cells, not bytes: a spinner glyph is three bytes.
        assert!(
            dpi_tui::width::visible_width(&in_border) <= 12,
            "got {in_border:?}"
        );
    }

    #[test]
    fn the_spinner_in_a_border_is_indicator_only() {
        let indicator = indicator(StatusIndicatorKind::Working, "a long message here");
        let spinner = indicator.render_spinner_in_border(4);
        assert!(spinner.chars().count() <= 4, "got {spinner:?}");
        assert!(
            !spinner.contains("long"),
            "the message is not part of the spinner"
        );
    }

    #[test]
    fn an_idle_status_is_two_blank_lines_of_the_full_width() {
        let idle = IdleStatus;
        let lines = idle.render(20);
        assert_eq!(lines.len(), 2);
        assert!(
            lines
                .iter()
                .all(|line| line.len() == 20 && line.trim().is_empty())
        );
    }

    #[test]
    fn the_retry_message_names_the_attempt_the_wait_and_the_cancel_key() {
        let progress = RetryProgress {
            attempt: 2,
            max_attempts: 5,
            delay_ms: 4000,
        };
        let message = retry_message(progress, 4);
        assert!(message.contains("(2/5)"), "got {message:?}");
        assert!(message.contains("in 4s"), "got {message:?}");
        assert!(message.contains("cancel"), "got {message:?}");
    }

    #[test]
    fn the_retry_countdown_ceilings_its_first_second_and_stops_at_zero() {
        let progress = RetryProgress {
            attempt: 1,
            max_attempts: 3,
            delay_ms: 2500,
        };
        let mut indicator = RetryStatusIndicator::new(None, progress);
        // 2500ms ceilings to three seconds, which is what `Math.ceil` shows first.
        assert_eq!(indicator.remaining_seconds(), 3);
        assert!(indicator.tick_second(), "still counting at two");
        assert_eq!(indicator.remaining_seconds(), 2);
        assert!(indicator.tick_second(), "still counting at one");
        assert_eq!(indicator.remaining_seconds(), 1);
        assert!(!indicator.tick_second(), "zero ends the countdown");
        // A host that keeps ticking must not restart it.
        assert!(!indicator.tick_second());
        assert_eq!(indicator.remaining_seconds(), 0);
    }

    #[test]
    fn the_compaction_label_depends_on_the_reason() {
        let manual = compaction_indicator(None, CompactionStatusReason::Manual, None);
        let threshold = compaction_indicator(None, CompactionStatusReason::Threshold, None);
        let overflow = compaction_indicator(None, CompactionStatusReason::Overflow, None);
        assert!(manual.render(80)[1].contains("Compacting context"));
        assert!(threshold.render(80)[1].contains("Auto-compacting"));
        // Only overflow says why the compaction was forced.
        assert!(overflow.render(80)[1].contains("overflow detected"));
        assert!(!threshold.render(80)[1].contains("overflow"));
    }

    #[test]
    fn custom_frames_are_passed_through_to_the_loader() {
        let options = WorkingIndicatorOptions {
            frames: Some(vec!["[1]".to_owned(), "[2]".to_owned()]),
            interval_ms: Some(100),
        };
        let theme = crate::modes::interactive::theme::theme::default_theme();
        let spinner: Painter = std::rc::Rc::new(move |text: &str| theme.fg("accent", text));
        let indicator = StatusIndicator::new(
            StatusIndicatorKind::Working,
            None,
            spinner.clone(),
            spinner,
            "busy",
            Some(options),
        );
        let spinner_text = indicator.render_spinner_in_border(10);
        assert!(
            spinner_text.contains("[1]") || spinner_text.contains("[2]"),
            "custom frames render verbatim, got {spinner_text:?}"
        );
    }
}
