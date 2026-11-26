// The full-screen renderer: a fixed viewport on the alternate screen.
//
// Ported from `TuiAltScreen` in packages/tui/src/tui-alt-screen.ts. Instead of the main screen's
// differential line repaint, this renderer paints the viewport row by row with absolute cursor
// addressing, so a frame's cost is the viewport rather than the transcript, and repositioning is
// free.
//
// State of the port, stated plainly so the gap is visible:
//
//   * Ported and verified against the render oracle byte for byte: the alternate-screen lifecycle
//     (enter/leave, autowrap, mouse tracking, synchronized output on exit), frame diffing by row,
//     full redraw on size change, cursor placement, and the viewport paint loop, including content
//     taller than the viewport clipped to its last `height` rows. The oracle's `alt-*` scenarios cover
//     first frames at twelve sizes, styled content, identical/growing/shrinking frames, resize, and
//     typed input.
//   * Not ported yet: the layout-frame pipeline (`renderLayoutFrame` with `ScrollView` boxes,
//     scrollbars, clip rects) and everything layered on it - scrolling and viewport key bindings,
//     mouse selection and copy, transcript search, flashes, the jump-to-end indicator, and Kitty
//     placement reuse. Until that lands this renderer draws the implicit document described above
//     (the child tree rendered at viewport width, tail-clipped) rather than a scrollable layout
//     frame, which is exactly the arrangement the recorded scenarios use.
//   * `altScreenActive` is set by `before_start`, as in the original, so a renderer that was never
//     started writes nothing.

use crate::terminal::Terminal;
use crate::terminal_image::{
    ImageProtocol, capabilities, delete_all_kitty_images, delete_all_kitty_placements,
    is_image_line,
};
use crate::tui::{CursorPos, Screen, StopOptions, TuiBase, TuiMode};
use crate::width::visible_width;

const ENTER_ALT_SCREEN: &str = "\x1b[?1049h";
const EXIT_ALT_SCREEN: &str = "\x1b[?1049l";
const DISABLE_AUTOWRAP: &str = "\x1b[?7l";
const ENABLE_AUTOWRAP: &str = "\x1b[?7h";
/// Button-motion tracking: clicks, wheel, selections and scrollbar drags, without every pointer move.
const ENABLE_BUTTON_MOTION_MOUSE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1004h\x1b[?1006h";
/// All-motion tracking, for terminals that forward movement cheaply.
const ENABLE_ALL_MOTION_MOUSE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1004h\x1b[?1006h";
const DISABLE_MOUSE: &str = "\x1b[?1006l\x1b[?1004l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
const BEGIN_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026h";
const END_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026l";

/// The alternate-screen renderer's frame state.
#[derive(Debug, Clone, Default)]
pub struct AltScreen {
    /// The lines painted last frame, one per terminal row.
    previous_screen: Vec<String>,
    previous_screen_width: usize,
    previous_screen_height: usize,
    /// From `start` until `stop`: outside that range the alternate screen is not ours to paint.
    alt_screen_active: bool,
    /// Whether mouse reporting is on; the terminal gets tracking sequences only then.
    mouse_enabled: bool,
}

/// A fullscreen TUI: the base plus the viewport renderer's frame state.
pub type TuiAltScreen = TuiBase<AltScreen>;

impl TuiBase<AltScreen> {
    /// A renderer that draws into the terminal's alternate screen.
    pub fn alt_screen(terminal: Box<dyn Terminal>) -> std::rc::Rc<std::cell::RefCell<Self>> {
        TuiBase::new(
            terminal,
            TuiMode::Fullscreen,
            AltScreen {
                mouse_enabled: true,
                ..AltScreen::default()
            },
        )
    }
}

impl AltScreen {
    /// Whether the alternate screen is currently ours.
    pub fn is_active(&self) -> bool {
        self.alt_screen_active
    }

    /// The lines painted last frame.
    pub fn screen_lines(&self) -> &[String] {
        &self.previous_screen
    }

    /// Enable or disable mouse reporting for the next frame.
    pub fn set_mouse_enabled(&mut self, enabled: bool) {
        self.mouse_enabled = enabled;
    }

    /// Delete every image this renderer placed, for a terminal that speaks Kitty.
    fn kitty_image_deletion(&self) -> String {
        if kitty_active() {
            delete_all_kitty_images()
        } else {
            String::new()
        }
    }

    fn mouse_sequence(&self) -> String {
        if !self.mouse_enabled {
            return String::new();
        }
        // Multiplexers lag when every pointer movement is forwarded, so they get button motion only.
        let term = std::env::var("TERM").unwrap_or_default().to_lowercase();
        let multiplexed = std::env::var_os("TMUX").is_some()
            || std::env::var_os("ZELLIJ").is_some()
            || std::env::var_os("STY").is_some()
            || term.starts_with("tmux")
            || term.starts_with("screen");
        if multiplexed {
            ENABLE_BUTTON_MOTION_MOUSE.to_string()
        } else {
            ENABLE_ALL_MOTION_MOUSE.to_string()
        }
    }
}

impl Screen for AltScreen {
    fn reset_render_state(&mut self) {
        self.previous_screen.clear();
        self.previous_screen_width = 0;
        self.previous_screen_height = 0;
    }

    fn before_start(&mut self, base: &TuiBase<Self>) {
        self.alt_screen_active = true;
        self.reset_render_state();
        let mouse = self.mouse_sequence();
        base.write(&format!(
            "{ENTER_ALT_SCREEN}{DISABLE_AUTOWRAP}{mouse}\x1b[2J\x1b[H\x1b[?25l"
        ));
    }

    fn before_stop(&mut self, base: &TuiBase<Self>, _options: StopOptions) {
        if !self.alt_screen_active {
            return;
        }
        let mouse = if self.mouse_enabled {
            DISABLE_MOUSE
        } else {
            ""
        };
        base.write(&format!(
            "{BEGIN_SYNCHRONIZED_OUTPUT}{}{mouse}{ENABLE_AUTOWRAP}{END_SYNCHRONIZED_OUTPUT}",
            self.kitty_image_deletion()
        ));
    }

    fn after_stop(&mut self, base: &TuiBase<Self>, options: StopOptions) {
        if !self.alt_screen_active {
            return;
        }
        self.alt_screen_active = false;
        if options.preserve_screen {
            base.write(&format!(
                "{BEGIN_SYNCHRONIZED_OUTPUT}{EXIT_ALT_SCREEN}\x1b[?25h{END_SYNCHRONIZED_OUTPUT}"
            ));
            return;
        }
        // Leaving the alternate screen restores the main screen, so the document is reprinted there
        // to leave the session's output behind.
        let width = base.columns().max(1);
        let mut document = base.resolve_fake_cursors(
            &base
                .render(width)
                .into_iter()
                .map(|line| crate::layout::strip_osc133_zone_prefix(&line))
                .collect::<Vec<_>>(),
        );
        base.apply_line_resets(&mut document);
        for line in document.iter_mut() {
            if !is_image_line(line) && visible_width(line) > width {
                *line = crate::transform::slice_by_column(line, 0, width, true);
            }
        }

        let mut buffer = format!("{BEGIN_SYNCHRONIZED_OUTPUT}{EXIT_ALT_SCREEN}{DISABLE_AUTOWRAP}");
        for (row, line) in document.iter().enumerate() {
            if row > 0 {
                buffer.push_str("\r\n");
            }
            buffer.push_str("\r\x1b[2K");
            buffer.push_str(line);
        }
        buffer.push_str(&format!(
            "\x1b[0m{ENABLE_AUTOWRAP}\r\n\x1b[?25h{END_SYNCHRONIZED_OUTPUT}"
        ));
        base.write(&buffer);
    }

    fn exit_restore_prefix(&self, color_scheme_notifications: bool) -> String {
        let prefix = format!(
            "{}\x1b[?25h",
            if color_scheme_notifications {
                "\x1b[?2031l"
            } else {
                ""
            }
        );
        if !self.alt_screen_active {
            return prefix;
        }
        let mouse = if self.mouse_enabled {
            DISABLE_MOUSE
        } else {
            ""
        };
        format!("{END_SYNCHRONIZED_OUTPUT}{mouse}{ENABLE_AUTOWRAP}{prefix}")
    }

    fn exit_restore_suffix(&self) -> String {
        // Kitty keyboard flags are per screen, so the terminal pops them before leaving the screen.
        if self.alt_screen_active {
            format!("{EXIT_ALT_SCREEN}\x1b[?25h")
        } else {
            String::new()
        }
    }

    fn draw(&mut self, base: &TuiBase<Self>) {
        if base.is_stopped() || !self.alt_screen_active {
            return;
        }
        let width = base.columns().max(1);
        let height = base.rows().max(1);
        // The original reuses the previous layout frame's render cache when only the viewport moved.
        // That cache belongs to the unported layout pipeline, so this port renders the document every
        // frame; consuming the flag keeps its meaning for the code that will read it.
        base.take_content_changed();

        // Viewport pipeline: render, resolve cursor markers, composite overlays, then clip to the
        // viewport. The layout-frame path replaces the first step once `ScrollView` is ported.
        let mut screen = base.resolve_fake_cursors(
            &base
                .render(width)
                .into_iter()
                .map(|line| crate::layout::strip_osc133_zone_prefix(&line))
                .collect::<Vec<_>>(),
        );
        screen = base.composite_overlays(screen, width, height);
        if screen.len() > height {
            screen.drain(..screen.len() - height);
        }
        screen.resize(height, String::new());

        let cursor_pos = base.extract_cursor_position(&mut screen, height);
        base.apply_line_resets(&mut screen);
        for line in screen.iter_mut() {
            if !is_image_line(line) && visible_width(line) > width {
                *line = crate::transform::slice_by_column(line, 0, width, true);
            }
        }

        let full_redraw = self.previous_screen.is_empty()
            || self.previous_screen_width != width
            || self.previous_screen_height != height;

        let mut buffer = String::from(BEGIN_SYNCHRONIZED_OUTPUT);
        if full_redraw {
            base.count_full_redraw();
            if kitty_active() {
                buffer.push_str(&delete_all_kitty_placements());
            } else {
                buffer.push_str("\x1b[2J");
            }
        }
        for (row, line) in screen.iter().enumerate() {
            if !full_redraw && self.previous_screen.get(row) == Some(line) {
                continue;
            }
            buffer.push_str(&format!("\x1b[{};1H\x1b[2K{line}", row + 1));
        }

        buffer.push_str(&cursor_sequence(base, cursor_pos, width));
        buffer.push_str(END_SYNCHRONIZED_OUTPUT);
        base.write(&buffer);

        self.previous_screen = screen;
        self.previous_screen_width = width;
        self.previous_screen_height = height;
    }
}

/// Whether the terminal speaks the Kitty graphics protocol.
fn kitty_active() -> bool {
    capabilities().images == Some(ImageProtocol::Kitty)
}

/// Move to the hardware cursor's cell and show or hide it; hide it when nothing claimed it.
fn cursor_sequence(
    base: &TuiBase<AltScreen>,
    cursor_pos: Option<CursorPos>,
    width: usize,
) -> String {
    match cursor_pos {
        Some(position) => format!(
            "\x1b[{};{}H{}",
            position.row + 1,
            width.min(position.col) + 1,
            if base.get_show_hardware_cursor() {
                "\x1b[?25h"
            } else {
                "\x1b[?25l"
            }
        ),
        None => "\x1b[?25l".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::basic::Text;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A terminal that writes into a shared buffer, so a test can read it back.
    struct SharedTerminal(Rc<RefCell<crate::terminal::VirtualTerminal>>);

    impl Terminal for SharedTerminal {
        fn start(&mut self, on_input: Box<dyn FnMut(&str)>, on_resize: Box<dyn FnMut()>) {
            self.0.borrow_mut().start(on_input, on_resize);
        }

        fn stop(&mut self) {
            self.0.borrow_mut().stop();
        }

        fn write(&mut self, data: &str) {
            self.0.borrow_mut().write(data);
        }

        fn columns(&self) -> usize {
            self.0.borrow().columns()
        }

        fn rows(&self) -> usize {
            self.0.borrow().rows()
        }

        fn kitty_protocol_active(&self) -> bool {
            self.0.borrow().kitty_protocol_active()
        }

        fn move_by(&mut self, lines: isize) {
            self.0.borrow_mut().move_by(lines);
        }

        fn hide_cursor(&mut self) {
            self.0.borrow_mut().hide_cursor();
        }

        fn show_cursor(&mut self) {
            self.0.borrow_mut().show_cursor();
        }

        fn clear_line(&mut self) {
            self.0.borrow_mut().clear_line();
        }

        fn clear_from_cursor(&mut self) {
            self.0.borrow_mut().clear_from_cursor();
        }

        fn clear_screen(&mut self) {
            self.0.borrow_mut().clear_screen();
        }

        fn set_title(&mut self, title: &str) {
            self.0.borrow_mut().set_title(title);
        }

        fn set_progress(&mut self, active: bool) {
            self.0.borrow_mut().set_progress(active);
        }

        fn set_program_status(&mut self, status: crate::program_status::ProgramStatus) {
            self.0.borrow_mut().set_program_status(status);
        }
    }

    #[test]
    fn an_unstarted_renderer_writes_nothing() {
        // Same contract the oracle's `alt-*` scenarios record: the alternate screen is not ours until
        // `start`, so a frame before that paints nothing at all.
        let terminal = Rc::new(RefCell::new(crate::terminal::VirtualTerminal::new(20, 6)));
        let base = TuiAltScreen::alt_screen(Box::new(SharedTerminal(Rc::clone(&terminal))));
        base.borrow()
            .add_child(Rc::new(RefCell::new(Text::new("one", 0, 0, None))));
        base.borrow().render_now(false);
        assert_eq!(terminal.borrow().output(), "");
    }

    #[test]
    fn start_enters_the_alternate_screen_and_the_first_frame_addresses_rows() {
        let terminal = Rc::new(RefCell::new(crate::terminal::VirtualTerminal::new(20, 3)));
        let base = TuiAltScreen::alt_screen(Box::new(SharedTerminal(Rc::clone(&terminal))));
        // Mouse tracking depends on the environment; off keeps the expected bytes exact.
        base.borrow()
            .with_screen(|screen| screen.set_mouse_enabled(false));
        base.borrow()
            .add_child(Rc::new(RefCell::new(Text::new("one", 0, 0, None))));

        TuiBase::start(&base);
        assert_eq!(
            terminal.borrow().output(),
            "\x1b[?1049h\x1b[?7l\x1b[2J\x1b[H\x1b[?25l\x1b[?2004h\x1b[?25l"
        );

        terminal.borrow_mut().take_output();
        base.borrow().render_now(false);
        let frame = terminal.borrow().output().to_string();
        assert!(
            frame.starts_with("\x1b[?2026h\x1b[2J"),
            "frame was {frame:?}"
        );
        assert!(
            frame.contains("\x1b[1;1H\x1b[2Kone                 \x1b[0m\x1b]8;;\x07"),
            "frame was {frame:?}"
        );
        assert!(
            frame.contains("\x1b[3;1H\x1b[2K"),
            "blank rows are painted too"
        );
        assert!(
            frame.ends_with("\x1b[?25l\x1b[?2026l"),
            "frame was {frame:?}"
        );
        assert_eq!(
            base.borrow()
                .with_screen(|screen| screen.screen_lines().len()),
            3
        );
    }
}
