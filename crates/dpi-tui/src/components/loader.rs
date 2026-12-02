// An animated loading line, ported from components/loader.ts.
//
// The original owns a `setInterval` and a `TUI` reference. Rust components cannot own a timer (no
// ambient event loop) and must not spawn a thread for a 80 ms animation, so the host drives time:
// it calls [`Loader::start`] once with its monotonic millisecond clock, asks [`Loader::next_deadline`]
// for the next frame's due time, and calls [`Loader::tick`] when the host's timer fires. This is the
// same contract `stdin_buffer` documents for its flush timeout.
//
// The renderer reference is a [`RenderHandle`] rather than a `&mut TUI`, so a mounted loader can
// request a repaint without the component tree and the renderer forming a reference cycle.

use crate::component::{Component, MouseEvent, MouseResult};
use crate::render_handle::RenderHandle;
use std::any::Any;

use super::basic::Text;
use super::style::Painter;

/// The default braille spinner.
const DEFAULT_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Default time between spinner frames, in milliseconds.
const DEFAULT_INTERVAL_MS: u64 = 80;

/// Spinner frames and frame interval.
#[derive(Debug, Clone, Default)]
pub struct LoaderIndicator {
    /// Frames to cycle through; an empty list hides the indicator. `None` keeps the default frames.
    pub frames: Option<Vec<String>>,
    /// Frame interval; zero or `None` keeps the default.
    pub interval_ms: Option<u64>,
}

/// A text line with a spinner in front of it.
pub struct Loader {
    text: Text,
    frames: Vec<String>,
    interval_ms: u64,
    current_frame: usize,
    running: bool,
    /// Custom frames are drawn verbatim, without the spinner colour, matching the original.
    render_indicator_verbatim: bool,
    spinner_color: Painter,
    message_color: Painter,
    message: String,
    render_handle: Option<RenderHandle>,
    /// Absolute host time of the next frame, or `None` while not animating.
    next_advance_at: Option<u64>,
}

impl Loader {
    /// A loader that asks `render_handle` for a repaint on every frame.
    pub fn new(
        render_handle: Option<RenderHandle>,
        spinner_color: Painter,
        message_color: Painter,
        message: impl Into<String>,
        indicator: Option<LoaderIndicator>,
    ) -> Self {
        let mut loader = Self {
            text: Text::new("", 1, 0, None),
            frames: DEFAULT_FRAMES
                .iter()
                .map(|frame| (*frame).to_string())
                .collect(),
            interval_ms: DEFAULT_INTERVAL_MS,
            current_frame: 0,
            running: false,
            render_indicator_verbatim: false,
            spinner_color,
            message_color,
            message: message.into(),
            render_handle,
            next_advance_at: None,
        };
        // The original constructor calls `setIndicator`, which sets the first frame's text.
        loader.apply_indicator(indicator);
        loader.update_display();
        loader
    }

    /// Begin animating from `now_ms`, a monotonic millisecond clock owned by the host.
    pub fn start(&mut self, now_ms: u64) {
        self.running = true;
        self.update_display();
        self.restart_animation(now_ms);
    }

    /// Stop animating. The current frame stays rendered.
    pub fn stop(&mut self) {
        self.running = false;
        self.next_advance_at = None;
    }

    /// Replace the message and repaint.
    pub fn set_message(&mut self, message: impl Into<String>) {
        self.message = message.into();
        self.update_display();
    }

    /// Replace the spinner configuration and restart the animation from `now_ms`.
    pub fn set_indicator(&mut self, indicator: Option<LoaderIndicator>, now_ms: u64) {
        self.apply_indicator(indicator);
        self.start(now_ms);
    }

    /// Advance frames whose deadline has passed. Safe to call at any time.
    pub fn tick(&mut self, now_ms: u64) {
        let Some(mut deadline) = self.next_advance_at else {
            return;
        };
        if self.frames.len() <= 1 {
            return;
        }
        let mut advanced = false;
        while now_ms >= deadline {
            self.current_frame = (self.current_frame + 1) % self.frames.len();
            deadline += self.interval_ms;
            advanced = true;
        }
        if advanced {
            self.next_advance_at = Some(deadline);
            self.update_display();
        }
    }

    /// Absolute time the next frame is due, or `None` when nothing is animating.
    pub fn next_deadline(&self) -> Option<u64> {
        self.next_advance_at
    }

    /// The message without decoration.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The index of the visible frame.
    pub fn current_frame(&self) -> usize {
        self.current_frame
    }

    /// Whether the animation is running.
    pub fn is_running(&self) -> bool {
        self.running
    }

    fn apply_indicator(&mut self, indicator: Option<LoaderIndicator>) {
        self.render_indicator_verbatim = indicator.is_some();
        let (frames, interval_ms) = match indicator {
            Some(indicator) => (
                indicator
                    .frames
                    .map(|frames| frames.to_vec())
                    .unwrap_or_else(default_frames),
                indicator
                    .interval_ms
                    .filter(|interval| *interval > 0)
                    .unwrap_or(DEFAULT_INTERVAL_MS),
            ),
            None => (default_frames(), DEFAULT_INTERVAL_MS),
        };
        self.frames = frames;
        self.interval_ms = interval_ms;
        self.current_frame = 0;
    }

    fn restart_animation(&mut self, now_ms: u64) {
        self.stop();
        self.running = true;
        if self.frames.len() <= 1 {
            return;
        }
        self.next_advance_at = Some(now_ms.saturating_add(self.interval_ms));
    }

    /// The current spinner frame, styled, without the message.
    ///
    /// Public because the coding agent's status indicator draws the spinner and the message in different
    /// places: the message goes in a box's border while the spinner stays inside it.
    pub fn rendered_indicator(&self) -> String {
        let frame = self
            .frames
            .get(self.current_frame)
            .cloned()
            .unwrap_or_default();
        if self.render_indicator_verbatim {
            frame
        } else {
            (self.spinner_color)(&frame)
        }
    }

    fn update_display(&mut self) {
        let rendered_frame = self.rendered_indicator();
        let indicator = if rendered_frame.is_empty() {
            String::new()
        } else {
            format!("{rendered_frame} ")
        };
        let message = (self.message_color)(&self.message);
        self.text.set_text(format!("{indicator}{message}"));
        if let Some(handle) = &self.render_handle {
            handle.request_render();
        }
    }
}

fn default_frames() -> Vec<String> {
    DEFAULT_FRAMES
        .iter()
        .map(|frame| (*frame).to_string())
        .collect()
}

impl Component for Loader {
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = vec![String::new()];
        lines.extend(self.text.render(width));
        lines
    }

    fn handle_mouse(&mut self, _event: MouseEvent) -> MouseResult {
        MouseResult::ignored()
    }

    fn invalidate(&mut self) {
        self.text.invalidate();
        self.update_display();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}
