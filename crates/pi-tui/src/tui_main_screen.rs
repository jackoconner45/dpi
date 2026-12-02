// The main-screen renderer: scrollback rendering with differential repaint.
//
// Ported from `TuiMainScreen` in packages/tui/src/tui-main-screen.ts. This renderer keeps the
// previous frame's lines, compares them line by line, and repaints only what changed, all inside
// `CSI 2026` synchronized output. It moves the cursor with relative moves, separates lines with
// `\r\n`, erases with `CSI 2K`, and clears the rows content vacated when it shrinks. The next frame's
// diff depends on these exact bytes, which is what makes the oracle fixture a real acceptance test.
//
// Deviation: the original writes a crash log (and, under `PI_TUI_DEBUG`, a frame dump) before
// throwing on an over-wide line. The port panics with the same message and skips the log files, since
// they are debug output, not terminal output.

use std::collections::BTreeSet;
use std::rc::Rc;

use crate::component::CURSOR_MARKER;
use crate::terminal::Terminal;
use crate::terminal_image::{delete_kitty_image, is_image_line};
use crate::tui::{BoundedWriter, CursorPos, Screen, StopOptions, TuiBase, TuiMode};
use crate::width::visible_width;

/// Prefix of every Kitty graphics sequence.
const KITTY_SEQUENCE_PREFIX: &str = "\x1b_G";

/// Beginning of synchronized output: the terminal buffers until the matching end.
const BEGIN_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026h";
/// End of synchronized output.
const END_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026l";

/// The main-screen renderer's saved frame state, mirroring `TuiMainScreenRenderState`.
///
/// Exposed for a host that has to hand the terminal to another program and restore the frame
/// afterwards. Images are dropped on restore, because the other program cleared them.
#[derive(Debug, Clone, Default)]
pub struct MainScreenRenderState {
    pub previous_lines: Vec<String>,
    pub previous_width: isize,
    pub previous_height: isize,
    pub cursor_row: usize,
    pub hardware_cursor_row: usize,
    pub max_lines_rendered: usize,
    pub previous_viewport_top: usize,
}

/// The scrollback renderer's frame state.
#[derive(Debug, Clone, Default)]
pub struct MainScreen {
    previous_lines: Vec<String>,
    /// The raw render output `previous_lines` was prepared from, as the segments it came in.
    ///
    /// Preparing a line - dropping OSC 133 markers, resolving fake cursors, removing cursor markers
    /// and appending the segment reset - is a pure function of the raw line and the fake-cursor
    /// setting, so a frame whose raw line is unchanged can take the prepared line from last frame
    /// instead of running the pipeline again. Keeping the segments rather than one flat buffer means
    /// an unchanged segment is recognised by its identity, with no line-by-line comparison at all.
    previous_raw: Vec<Rc<Vec<String>>>,
    /// Whether the last frame composited overlays. Composed lines are not a function of their raw
    /// line, so the next frame cannot reuse them.
    previous_had_overlays: bool,
    /// The fake-cursor setting the prepared lines were produced with.
    previous_show_hardware: bool,
    previous_kitty_image_ids: BTreeSet<u64>,
    /// Previous frame width, or 0 before the first frame (`-1` after a forced reset).
    previous_width: isize,
    previous_height: isize,
    cursor_row: usize,
    hardware_cursor_row: usize,
    max_lines_rendered: usize,
    previous_viewport_top: usize,
}

/// A main-screen TUI: the base plus this renderer's frame state.
pub type TuiMainScreen = TuiBase<MainScreen>;

impl TuiBase<MainScreen> {
    /// A renderer that draws into the terminal's main screen and scrollback.
    pub fn main_screen(terminal: Box<dyn Terminal>) -> std::rc::Rc<std::cell::RefCell<Self>> {
        TuiBase::new(terminal, TuiMode::Regular, MainScreen::default())
    }
}

impl MainScreen {
    /// The saved frame state, for a host taking the terminal over.
    pub fn capture_render_state(&self) -> MainScreenRenderState {
        MainScreenRenderState {
            previous_lines: self.previous_lines.clone(),
            previous_width: self.previous_width,
            previous_height: self.previous_height,
            cursor_row: self.cursor_row,
            hardware_cursor_row: self.hardware_cursor_row,
            max_lines_rendered: self.max_lines_rendered,
            previous_viewport_top: self.previous_viewport_top,
        }
    }

    /// Restore saved frame state. Image lines become empty, because the images are gone.
    pub fn restore_render_state(&mut self, state: MainScreenRenderState) {
        self.previous_lines = state
            .previous_lines
            .into_iter()
            .map(|line| {
                if is_image_line(&line) {
                    String::new()
                } else {
                    line
                }
            })
            .collect();
        // The prepared lines no longer match the raw lines they came from, so nothing may be reused.
        self.previous_raw.clear();
        self.previous_had_overlays = true;
        self.previous_kitty_image_ids.clear();
        self.previous_width = state.previous_width;
        self.previous_height = state.previous_height;
        self.cursor_row = state.cursor_row;
        self.hardware_cursor_row = state.hardware_cursor_row;
        self.max_lines_rendered = state.max_lines_rendered;
        self.previous_viewport_top = state.previous_viewport_top;
    }
}

impl Screen for MainScreen {
    fn reset_render_state(&mut self) {
        self.previous_lines.clear();
        self.previous_raw.clear();
        self.previous_had_overlays = false;
        // -1 rather than 0: 0 means "no frame yet", -1 means "the next frame must not compare sizes".
        self.previous_width = -1;
        self.previous_height = -1;
        self.cursor_row = 0;
        self.hardware_cursor_row = 0;
        self.max_lines_rendered = 0;
        self.previous_viewport_top = 0;
    }

    fn before_stop(&mut self, base: &TuiBase<Self>, options: StopOptions) {
        if options.preserve_screen || self.previous_lines.is_empty() {
            return;
        }
        // A trailing space lets the shell's prompt overwrite nothing, and the newline leaves the
        // shell below the rendered frame.
        base.write(" ");
        let target_row = self.previous_lines.len();
        let line_diff = target_row as isize - self.hardware_cursor_row as isize;
        if line_diff > 0 {
            base.write(&format!("\x1b[{line_diff}B"));
        } else if line_diff < 0 {
            base.write(&format!("\x1b[{}A", -line_diff));
        }
        base.write("\r\n");
    }

    fn draw(&mut self, base: &TuiBase<Self>) {
        if base.is_stopped() {
            return;
        }
        let width = base.columns();
        let height = base.rows();
        let width_changed = self.previous_width != 0 && self.previous_width != width as isize;
        let height_changed = self.previous_height != 0 && self.previous_height != height as isize;
        let previous_buffer_length = if self.previous_height > 0 {
            self.previous_viewport_top + self.previous_height as usize
        } else {
            height
        };
        let mut prev_viewport_top = if height_changed {
            previous_buffer_length.saturating_sub(height)
        } else {
            self.previous_viewport_top
        };
        let mut viewport_top = prev_viewport_top;
        let mut hardware_cursor_row = self.hardware_cursor_row as isize;

        // Resolve fake cursors before compositing so overlays and line slicing see plain SGR codes,
        // and drop OSC 133 markers: the terminal reads 133;A as a new shell prompt.
        let raw = base.render_segments(width);
        let has_overlays = base.has_overlay_entries();
        let show_hardware = base.show_hardware_cursor_setting();
        // A frame may take last frame's prepared lines where its raw line is unchanged: nothing
        // composed them, the fake-cursor setting they were prepared with has not moved, and last
        // frame held no image, whose block bookkeeping reads the previous lines.
        let reusable = !has_overlays
            && !self.previous_had_overlays
            && !self.previous_raw.is_empty()
            && self.previous_kitty_image_ids.is_empty()
            && show_hardware == self.previous_show_hardware;
        // Read before the reuse pass moves the lines out of the frame state.
        let had_previous_frame = !self.previous_lines.is_empty();

        let (new_lines, cursor_pos, frame_has_images, reused_diff) = if reusable {
            let (lines, cursor_pos, has_images, changed) =
                self.reuse_prepared_lines(base, &raw, show_hardware, height);
            (lines, cursor_pos, has_images, Some(changed))
        } else {
            let (lines, cursor_pos, has_images) =
                self.prepare_frame(base, &raw, width, height, has_overlays, show_hardware);
            (lines, cursor_pos, has_images, None)
        };
        // Recorded before the frame returns, so every early return below leaves the next frame a
        // consistent view of what it may reuse.
        self.previous_raw = raw;
        self.previous_had_overlays = has_overlays;
        self.previous_show_hardware = show_hardware;

        if !had_previous_frame && !width_changed && !height_changed {
            self.full_render(base, width, height, new_lines, false, cursor_pos);
            return;
        }
        // Width changes always need a full re-render because wrapping changes.
        if width_changed {
            self.full_render(base, width, height, new_lines.clone(), true, cursor_pos);
            return;
        }
        // Height changes normally realign the viewport. Termux changes height when its software
        // keyboard shows, where a full redraw would replay the whole history, so it keeps going.
        if height_changed && !is_termux_session() {
            self.full_render(base, width, height, new_lines.clone(), true, cursor_pos);
            return;
        }
        // Content shrank below the working area: repaint to clear the rows it left behind. Overlays
        // need the padding, so this only applies without them.
        if base.get_clear_on_shrink()
            && new_lines.len() < self.max_lines_rendered
            && !base.has_overlay_entries()
        {
            self.full_render(base, width, height, new_lines.clone(), true, cursor_pos);
            return;
        }

        let (mut first_changed, mut last_changed) = match reused_diff {
            // The reuse pass already compared the lines it had to prepare; the lines it kept are
            // the last frame's own strings, so they cannot have changed.
            Some(diff) => diff,
            None => diff_lines(&self.previous_lines, &new_lines),
        };
        let appended_lines = new_lines.len() > self.previous_lines.len();
        if appended_lines {
            if first_changed == -1 {
                first_changed = self.previous_lines.len() as isize;
            }
            last_changed = new_lines.len() as isize - 1;
        }
        // Image blocks must not be split by a repaint, but finding them costs a scan of the whole
        // buffer twice over, so a frame whose images are the same as the last one's skips it.
        if first_changed != -1 && (frame_has_images || !self.previous_kitty_image_ids.is_empty()) {
            let (expanded_first, expanded_last) = self.expand_changed_range_for_kitty_images(
                first_changed as usize,
                last_changed as usize,
                &new_lines,
            );
            first_changed = expanded_first as isize;
            last_changed = expanded_last as isize;
        }
        let append_start = appended_lines
            && first_changed == self.previous_lines.len() as isize
            && first_changed > 0;

        // No changes: only the hardware cursor may have moved. The lines still go back into the
        // frame state, because a reuse pass may have moved them out of it.
        if first_changed == -1 {
            self.position_hardware_cursor(base, cursor_pos, new_lines.len());
            self.previous_viewport_top = prev_viewport_top;
            self.previous_height = height as isize;
            self.previous_lines = new_lines;
            return;
        }

        // Every change is in deleted lines: nothing to paint, only rows to erase.
        if first_changed >= new_lines.len() as isize {
            if self.previous_lines.len() > new_lines.len() {
                let mut output = BoundedWriter::new(|data: &str| base.write(data));
                output.append(BEGIN_SYNCHRONIZED_OUTPUT);
                if frame_has_images || !self.previous_kitty_image_ids.is_empty() {
                    output.append(&self.delete_changed_kitty_images(first_changed, last_changed));
                }
                // Move to the end of the new content, clamped to 0 for empty content.
                let target_row = new_lines.len().saturating_sub(1);
                if (target_row as isize) < prev_viewport_top as isize {
                    self.full_render(base, width, height, new_lines.clone(), true, cursor_pos);
                    return;
                }
                let line_diff = compute_line_diff(
                    target_row as isize,
                    hardware_cursor_row,
                    prev_viewport_top,
                    viewport_top,
                );
                if line_diff > 0 {
                    output.append(&format!("\x1b[{line_diff}B"));
                } else if line_diff < 0 {
                    output.append(&format!("\x1b[{}A", -line_diff));
                }
                output.append("\r");
                // Clear the extra lines without scrolling.
                let extra_lines = self.previous_lines.len() - new_lines.len();
                if extra_lines > height {
                    self.full_render(base, width, height, new_lines.clone(), true, cursor_pos);
                    return;
                }
                let clear_start_offset = usize::from(!new_lines.is_empty());
                if extra_lines > 0 && clear_start_offset > 0 {
                    output.append(&format!("\x1b[{clear_start_offset}B"));
                }
                for index in 0..extra_lines {
                    output.append("\r\x1b[2K");
                    if index < extra_lines - 1 {
                        output.append("\x1b[1B");
                    }
                }
                let move_back = extra_lines - 1 + clear_start_offset;
                if move_back > 0 {
                    output.append(&format!("\x1b[{move_back}A"));
                }
                output.append(END_SYNCHRONIZED_OUTPUT);
                output.flush();
                self.cursor_row = target_row;
                self.hardware_cursor_row = target_row;
            }
            self.position_hardware_cursor(base, cursor_pos, new_lines.len());
            self.previous_kitty_image_ids = if frame_has_images {
                self.collect_kitty_image_ids(&new_lines)
            } else {
                BTreeSet::new()
            };
            self.previous_lines = new_lines;
            self.previous_width = width as isize;
            self.previous_height = height as isize;
            self.previous_viewport_top = prev_viewport_top;
            return;
        }

        // A differential repaint can only touch what was visible; above the viewport needs a full
        // redraw.
        if (first_changed as usize) < prev_viewport_top {
            self.full_render(base, width, height, new_lines.clone(), true, cursor_pos);
            return;
        }

        let mut output = BoundedWriter::new(|data: &str| base.write(data));
        output.append(BEGIN_SYNCHRONIZED_OUTPUT);
        if frame_has_images || !self.previous_kitty_image_ids.is_empty() {
            output.append(&self.delete_changed_kitty_images(first_changed, last_changed));
        }
        let prev_viewport_bottom = prev_viewport_top as isize + height as isize - 1;
        let move_target_row = if append_start {
            first_changed - 1
        } else {
            first_changed
        };
        if move_target_row > prev_viewport_bottom {
            // Scroll the content up by writing newlines at the bottom of the viewport.
            let current_screen_row =
                (hardware_cursor_row - prev_viewport_top as isize).clamp(0, height as isize - 1);
            let move_to_bottom = height as isize - 1 - current_screen_row;
            if move_to_bottom > 0 {
                output.append(&format!("\x1b[{move_to_bottom}B"));
            }
            let scroll = move_target_row - prev_viewport_bottom;
            output.append(&"\r\n".repeat(scroll as usize));
            prev_viewport_top += scroll as usize;
            viewport_top += scroll as usize;
            hardware_cursor_row = move_target_row;
        }

        let line_diff = compute_line_diff(
            move_target_row,
            hardware_cursor_row,
            prev_viewport_top,
            viewport_top,
        );
        if line_diff > 0 {
            output.append(&format!("\x1b[{line_diff}B"));
        } else if line_diff < 0 {
            output.append(&format!("\x1b[{}A", -line_diff));
        }

        output.append(if append_start { "\r\n" } else { "\r" });

        // Paint from the first changed line through the last one, not to the end of the buffer.
        let render_end = last_changed.min(new_lines.len() as isize - 1);
        let mut index = first_changed;
        while index <= render_end {
            if index > first_changed {
                output.append("\r\n");
            }
            let line_index = index as usize;
            let line = &new_lines[line_index];
            let image = is_image_line(line);
            let image_reserved_rows = if image {
                self.get_kitty_image_reserved_rows(
                    &new_lines,
                    line_index,
                    Some(render_end as usize),
                )
            } else {
                1
            };
            if image_reserved_rows > 1 {
                let image_start_screen_row = index - viewport_top as isize;
                if image_start_screen_row < 0
                    || image_start_screen_row + image_reserved_rows as isize > height as isize
                {
                    self.full_render(base, width, height, new_lines.clone(), true, cursor_pos);
                    return;
                }
                output.append("\x1b[2K");
                for _ in 1..image_reserved_rows {
                    output.append("\r\n\x1b[2K");
                }
                output.append(&format!("\x1b[{}A", image_reserved_rows - 1));
                output.append(line);
                output.append(&format!("\x1b[{}B", image_reserved_rows - 1));
                index += image_reserved_rows as isize;
                continue;
            }

            output.append("\x1b[2K");
            if !image && visible_width(line) > width {
                // The original also writes a crash log here; the terminal output is what matters.
                panic!(
                    "Rendered line {line_index} exceeds terminal width ({} > {width}).\n\n\
                     This is likely caused by a custom TUI component not truncating its output.\n\
                     Use visible_width() to measure and truncate_to_width() to truncate lines.",
                    visible_width(line)
                );
            }
            output.append(line);
            index += 1;
        }

        // Track where the cursor ended up after painting.
        let mut final_cursor_row = render_end;

        // Rows the new content no longer fills are erased, then the cursor returns to the content.
        if self.previous_lines.len() > new_lines.len() {
            if render_end < new_lines.len() as isize - 1 {
                let move_down = new_lines.len() as isize - 1 - render_end;
                output.append(&format!("\x1b[{move_down}B"));
                final_cursor_row = new_lines.len() as isize - 1;
            }
            let extra_lines = self.previous_lines.len() - new_lines.len();
            for _ in new_lines.len()..self.previous_lines.len() {
                output.append("\r\n\x1b[2K");
            }
            output.append(&format!("\x1b[{extra_lines}A"));
        }

        output.append(END_SYNCHRONIZED_OUTPUT);
        output.flush();

        // `cursor_row` tracks the end of the content, used for viewport math; `hardware_cursor_row`
        // tracks where the terminal cursor actually is, used for relative moves.
        self.cursor_row = new_lines.len().saturating_sub(1);
        self.hardware_cursor_row = final_cursor_row.max(0) as usize;
        self.max_lines_rendered = self.max_lines_rendered.max(new_lines.len());
        self.previous_viewport_top =
            (prev_viewport_top as isize).max(final_cursor_row - height as isize + 1) as usize;

        self.position_hardware_cursor(base, cursor_pos, new_lines.len());

        self.previous_kitty_image_ids = if frame_has_images {
            self.collect_kitty_image_ids(&new_lines)
        } else {
            BTreeSet::new()
        };
        self.previous_lines = new_lines;
        self.previous_width = width as isize;
        self.previous_height = height as isize;
    }
}

impl MainScreen {
    /// Build the frame's prepared lines, taking last frame's line wherever the raw line is unchanged.
    ///
    /// Returns the lines, the cursor position, whether the frame holds an image line, and the first
    /// and last changed line. Segments are compared by identity first: an unchanged segment is
    /// moved over as a block, with no line-by-line comparison and no pipeline work. Inside a changed
    /// segment each line is still compared, so a frame that appends one paragraph only prepares the
    /// lines that paragraph touched.
    fn reuse_prepared_lines(
        &mut self,
        base: &TuiBase<Self>,
        raw: &[Rc<Vec<String>>],
        show_hardware: bool,
        height: usize,
    ) -> (Vec<String>, Option<CursorPos>, bool, (isize, isize)) {
        let previous_parts = std::mem::take(&mut self.previous_raw);
        let previous = PreviousFrame::new(previous_parts);
        let mut lines = Vec::with_capacity(previous.len().max(raw.iter().map(|part| part.len()).sum()));
        // Last frame held no image line (see the caller's reuse condition), so only a line prepared
        // now can make this frame an image frame.
        let mut has_images = false;
        let mut first_changed: isize = -1;
        let mut last_changed: isize = -1;
        let mut flat = 0usize;
        for (part_index, part) in raw.iter().enumerate() {
            let same_place = previous.part_start(part_index) == Some(flat);
            let identical = previous
                .part(part_index)
                .is_some_and(|previous_part| Rc::ptr_eq(previous_part, part));
            if identical && same_place {
                for offset in 0..part.len() {
                    lines.push(std::mem::take(&mut self.previous_lines[flat + offset]));
                }
            } else {
                for (offset, raw_line) in part.iter().enumerate() {
                    let index = flat + offset;
                    let unchanged = previous.line(index) == Some(raw_line.as_str());
                    if unchanged && index < self.previous_lines.len() {
                        lines.push(std::mem::take(&mut self.previous_lines[index]));
                        continue;
                    }
                    let (prepared, image) = base.prepare_line(raw_line, show_hardware);
                    has_images |= image;
                    if self.previous_lines.get(index) != Some(&prepared) {
                        if first_changed == -1 {
                            first_changed = index as isize;
                        }
                        last_changed = index as isize;
                    }
                    lines.push(prepared);
                }
            }
            flat += part.len();
        }
        // Rows the content no longer fills are changes too, exactly as a line-by-line diff counts
        // them: the new side is empty there.
        if lines.len() < self.previous_lines.len() {
            if first_changed == -1 {
                first_changed = lines.len() as isize;
            }
            last_changed = self.previous_lines.len() as isize - 1;
        }
        let cursor_pos = cursor_position_in(raw, height);
        (lines, cursor_pos, has_images, (first_changed, last_changed))
    }

    /// Build the frame's prepared lines from scratch: every line goes through the pipeline.
    fn prepare_frame(
        &self,
        base: &TuiBase<Self>,
        raw: &[Rc<Vec<String>>],
        width: usize,
        height: usize,
        has_overlays: bool,
        show_hardware: bool,
    ) -> (Vec<String>, Option<CursorPos>, bool) {
        if has_overlays {
            // Overlays are composited onto plain lines, so this path cannot fuse the reset in.
            let mut lines: Vec<String> = raw
                .iter()
                .flat_map(|part| part.iter().cloned())
                .collect();
            base.prepare_lines_in_place(&mut lines);
            lines = base.composite_overlays(lines, width, height);
            // The cursor marker must be found before the resets normalize the line away.
            let cursor_pos = base.extract_cursor_position(&mut lines, height);
            // The reset pass classifies every line, so it also reports whether this frame has
            // images: a frame without any can skip the kitty bookkeeping entirely.
            let has_images = base.apply_line_resets_reporting_images(&mut lines);
            return (lines, cursor_pos, has_images);
        }
        let mut lines = Vec::with_capacity(raw.iter().map(|part| part.len()).sum());
        let mut has_images = false;
        for part in raw {
            for raw_line in part.iter() {
                let (prepared, image) = base.prepare_line(raw_line, show_hardware);
                has_images |= image;
                lines.push(prepared);
            }
        }
        let cursor_pos = cursor_position_in(raw, height);
        (lines, cursor_pos, has_images)
    }

    /// Paint every line, optionally clearing the screen and scrollback first.
    ///
    /// Takes the lines by value: a full render replaces the frame, so keeping them costs a move
    /// instead of a copy of every line in the transcript.
    fn full_render(
        &mut self,
        base: &TuiBase<Self>,
        width: usize,
        height: usize,
        new_lines: Vec<String>,
        clear: bool,
        cursor_pos: Option<CursorPos>,
    ) {
        base.count_full_redraw();
        let mut output = BoundedWriter::new(|data: &str| base.write(data));
        output.append(BEGIN_SYNCHRONIZED_OUTPUT);
        if clear {
            output.append(&self.delete_kitty_images(self.previous_kitty_image_ids.iter().copied()));
            // Clear the screen, home, then clear the scrollback.
            output.append("\x1b[2J\x1b[H\x1b[3J");
        }
        let mut index = 0usize;
        let mut frame_has_images = false;
        while index < new_lines.len() {
            if index > 0 {
                output.append("\r\n");
            }
            let line = &new_lines[index];
            let image = is_image_line(line);
            frame_has_images |= image;
            let image_reserved_rows = if image {
                self.get_kitty_image_reserved_rows(&new_lines, index, None)
            } else {
                1
            };
            if image_reserved_rows > 1 && image_reserved_rows <= height {
                for _ in 1..image_reserved_rows {
                    output.append("\r\n");
                }
                output.append(&format!("\x1b[{}A", image_reserved_rows - 1));
                output.append(line);
                output.append(&format!("\x1b[{}B", image_reserved_rows - 1));
                index += image_reserved_rows;
                continue;
            }
            output.append(line);
            index += 1;
        }
        output.append(END_SYNCHRONIZED_OUTPUT);
        output.flush();

        self.cursor_row = new_lines.len().saturating_sub(1);
        self.hardware_cursor_row = self.cursor_row;
        if clear {
            self.max_lines_rendered = new_lines.len();
        } else {
            self.max_lines_rendered = self.max_lines_rendered.max(new_lines.len());
        }
        let buffer_length = height.max(new_lines.len());
        self.previous_viewport_top = buffer_length.saturating_sub(height);
        self.position_hardware_cursor(base, cursor_pos, new_lines.len());
        self.previous_kitty_image_ids = if frame_has_images {
            self.collect_kitty_image_ids(&new_lines)
        } else {
            BTreeSet::new()
        };
        self.previous_lines = new_lines;
        self.previous_width = width as isize;
        self.previous_height = height as isize;
    }

    /// Move the real cursor to the focused component's marker, or hide it.
    fn position_hardware_cursor(
        &mut self,
        base: &TuiBase<Self>,
        cursor_pos: Option<CursorPos>,
        total_lines: usize,
    ) {
        let Some(cursor_pos) = cursor_pos.filter(|_| total_lines > 0) else {
            base.hide_cursor_now();
            return;
        };
        let target_row = cursor_pos.row.min(total_lines - 1);
        let target_col = cursor_pos.col;

        let row_delta = target_row as isize - self.hardware_cursor_row as isize;
        let mut buffer = String::new();
        if row_delta > 0 {
            buffer.push_str(&format!("\x1b[{row_delta}B"));
        } else if row_delta < 0 {
            buffer.push_str(&format!("\x1b[{}A", -row_delta));
        }
        // Absolute column, 1-indexed.
        buffer.push_str(&format!("\x1b[{}G", target_col + 1));
        base.write(&buffer);

        self.hardware_cursor_row = target_row;
        if base.get_show_hardware_cursor() {
            base.show_cursor_now();
        } else {
            base.hide_cursor_now();
        }
    }

    fn collect_kitty_image_ids(&self, lines: &[String]) -> BTreeSet<u64> {
        let mut ids = BTreeSet::new();
        for line in lines {
            for id in extract_kitty_image_ids(line) {
                ids.insert(id);
            }
        }
        ids
    }

    fn delete_kitty_images(&self, ids: impl Iterator<Item = u64>) -> String {
        let mut buffer = String::new();
        for id in ids {
            buffer.push_str(&delete_kitty_image(id));
        }
        buffer
    }

    /// Rows a multi-row image line reserves, bounded by the paint range and the trailing blank rows
    /// that belong to it.
    fn get_kitty_image_reserved_rows(
        &self,
        lines: &[String],
        index: usize,
        max_index: Option<usize>,
    ) -> usize {
        let rows = extract_kitty_image_rows(lines.get(index).map(String::as_str).unwrap_or(""));
        if rows <= 1 {
            return 1;
        }
        let max_index = max_index.unwrap_or(lines.len().saturating_sub(1));
        let max_rows = rows
            .min(max_index.saturating_sub(index) + 1)
            .min(lines.len() - index);
        let mut reserved_rows = 1;
        while reserved_rows < max_rows {
            let line = lines
                .get(index + reserved_rows)
                .map(String::as_str)
                .unwrap_or("");
            if is_image_line(line) || visible_width(line) > 0 {
                break;
            }
            reserved_rows += 1;
        }
        reserved_rows
    }

    /// Grow the changed range to cover whole image blocks, so a repaint never splits one.
    fn expand_changed_range_for_kitty_images(
        &self,
        first_changed: usize,
        last_changed: usize,
        new_lines: &[String],
    ) -> (usize, usize) {
        let mut expanded_first = first_changed;
        let mut expanded_last = last_changed;
        let mut expand_for = |lines: &[String]| {
            for index in 0..lines.len() {
                if extract_kitty_image_ids(&lines[index]).is_empty() {
                    continue;
                }
                let block_end = index + self.get_kitty_image_reserved_rows(lines, index, None) - 1;
                if index >= first_changed || (index <= last_changed && block_end >= first_changed) {
                    expanded_first = expanded_first.min(index);
                    expanded_last = expanded_last.max(block_end);
                }
            }
        };
        expand_for(&self.previous_lines);
        expand_for(new_lines);
        (expanded_first, expanded_last)
    }

    fn delete_changed_kitty_images(&self, first_changed: isize, last_changed: isize) -> String {
        if first_changed < 0 || last_changed < first_changed {
            return String::new();
        }
        let Some(last_previous_line) = self.previous_lines.len().checked_sub(1) else {
            return String::new();
        };
        let mut ids = BTreeSet::new();
        let max_line = (last_changed as usize).min(last_previous_line);
        for index in first_changed as usize..=max_line {
            let line = self
                .previous_lines
                .get(index)
                .map(String::as_str)
                .unwrap_or("");
            for id in extract_kitty_image_ids(line) {
                ids.insert(id);
            }
        }
        self.delete_kitty_images(ids.into_iter())
    }
}

/// The first and last line that differs between two frames, or `(-1, -1)` when none does.
fn diff_lines(previous: &[String], new: &[String]) -> (isize, isize) {
    let mut first_changed: isize = -1;
    let mut last_changed: isize = -1;
    let max_lines = new.len().max(previous.len());
    for index in 0..max_lines {
        let old_line = previous.get(index).map(String::as_str).unwrap_or("");
        let new_line = new.get(index).map(String::as_str).unwrap_or("");
        if old_line != new_line {
            if first_changed == -1 {
                first_changed = index as isize;
            }
            last_changed = index as isize;
        }
    }
    (first_changed, last_changed)
}

/// The bottom-most cursor marker in the viewport, as `TuiBase::extract_cursor_position` finds it,
/// without touching the lines.
///
/// The marker and the fake-cursor markers around it are zero-width, so the column is the same
/// whether it is measured before or after they are resolved.
fn cursor_position_in(parts: &[Rc<Vec<String>>], height: usize) -> Option<CursorPos> {
    let total: usize = parts.iter().map(|part| part.len()).sum();
    let viewport_top = total.saturating_sub(height);
    let mut row = total;
    for part in parts.iter().rev() {
        for line in part.iter().rev() {
            row -= 1;
            if row < viewport_top {
                return None;
            }
            if let Some(marker) = line.find(CURSOR_MARKER) {
                return Some(CursorPos {
                    row,
                    col: visible_width(&line[..marker]),
                });
            }
        }
    }
    None
}

/// The previous frame's raw segments, addressed by flat line index.
struct PreviousFrame {
    parts: Vec<Rc<Vec<String>>>,
    /// Flat index each segment starts at.
    starts: Vec<usize>,
    len: usize,
}

impl PreviousFrame {
    fn new(parts: Vec<Rc<Vec<String>>>) -> Self {
        let mut starts = Vec::with_capacity(parts.len());
        let mut total = 0usize;
        for part in &parts {
            starts.push(total);
            total += part.len();
        }
        Self {
            parts,
            starts,
            len: total,
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn part(&self, index: usize) -> Option<&Rc<Vec<String>>> {
        self.parts.get(index)
    }

    fn part_start(&self, index: usize) -> Option<usize> {
        self.starts.get(index).copied()
    }

    fn line(&self, index: usize) -> Option<&str> {
        if index >= self.len {
            return None;
        }
        let part = self
            .starts
            .partition_point(|start| *start <= index)
            .checked_sub(1)?;
        let start = self.starts[part];
        self.parts.get(part)?.get(index - start).map(String::as_str)
    }
}

/// Line difference between the terminal cursor's screen row and a target row.
fn compute_line_diff(
    target_row: isize,
    hardware_cursor_row: isize,
    prev_viewport_top: usize,
    viewport_top: usize,
) -> isize {
    let current_screen_row = hardware_cursor_row - prev_viewport_top as isize;
    let target_screen_row = target_row - viewport_top as isize;
    target_screen_row - current_screen_row
}

/// Whether this is a Termux session, whose height changes when the software keyboard shows.
fn is_termux_session() -> bool {
    std::env::var_os("TERMUX_VERSION").is_some_and(|value| !value.is_empty())
}

/// The image ids declared by the first Kitty sequence on a line, matching `extractKittyImageIds`.
fn extract_kitty_image_ids(line: &str) -> Vec<u64> {
    let Some(header) = parse_kitty_image_header(line) else {
        return Vec::new();
    };
    header.ids
}

/// The row count declared by the first Kitty sequence on a line, defaulting to 1.
fn extract_kitty_image_rows(line: &str) -> usize {
    parse_kitty_image_header(line).map_or(1, |header| header.rows)
}

struct KittyImageHeader {
    ids: Vec<u64>,
    rows: usize,
}

/// Parse `\x1b_G{controls};...` into the image ids and row count it declares.
fn parse_kitty_image_header(line: &str) -> Option<KittyImageHeader> {
    let sequence_start = line.find(KITTY_SEQUENCE_PREFIX)?;
    let params_start = sequence_start + KITTY_SEQUENCE_PREFIX.len();
    let params_end = line[params_start..].find(';')? + params_start;

    let mut ids = Vec::new();
    let mut rows = 1;
    for param in line[params_start..params_end].split(',') {
        let mut pair = param.splitn(2, '=');
        let key = pair.next().unwrap_or("");
        let Some(value) = pair.next() else {
            continue;
        };
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(number) = value.parse::<u64>() else {
            continue;
        };
        if number == 0 || number > u32::MAX as u64 {
            continue;
        }
        match key {
            "i" => ids.push(number),
            "r" => rows = number as usize,
            _ => {}
        }
    }
    Some(KittyImageHeader { ids, rows })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::basic::Text;
    use crate::terminal::VirtualTerminal;
    use crate::tui::StopOptions;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn base_with_one_line() -> (
        std::rc::Rc<RefCell<TuiMainScreen>>,
        std::rc::Rc<RefCell<VirtualTerminal>>,
    ) {
        // The terminal is inspected through a second handle, so the test never borrows the base while
        // it renders.
        let terminal = Rc::new(RefCell::new(VirtualTerminal::new(20, 6)));
        let base = TuiMainScreen::main_screen(Box::new(SharedTerminal(Rc::clone(&terminal))));
        base.borrow()
            .add_child(Rc::new(RefCell::new(Text::new("one", 0, 0, None))));
        base.borrow().render_now(false);
        terminal.borrow_mut().take_output();
        (base, terminal)
    }

    /// A terminal that writes into a shared buffer, so a test can read it back.
    struct SharedTerminal(Rc<RefCell<VirtualTerminal>>);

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
    fn stop_leaves_the_shell_below_the_frame() {
        let (base, terminal) = base_with_one_line();
        base.borrow().stop(StopOptions::default());
        assert_eq!(
            terminal.borrow().output(),
            " \x1b[1B\r\n\x1b[?25h\x1b[?2004l"
        );
    }

    #[test]
    fn stopping_with_preserve_screen_leaves_the_frame_alone() {
        let (base, terminal) = base_with_one_line();
        base.borrow().stop(StopOptions {
            preserve_screen: true,
        });
        assert_eq!(terminal.borrow().output(), "\x1b[?25h\x1b[?2004l");
    }

    #[test]
    fn a_second_identical_frame_only_hides_the_cursor() {
        let (base, terminal) = base_with_one_line();
        base.borrow().render_now(false);
        assert_eq!(terminal.borrow().output(), "\x1b[?25l");
    }
}
