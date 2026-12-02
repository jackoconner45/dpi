// Single-line text input with horizontal scrolling, ported from components/input.ts.
//
// The value is a `String` and the cursor a UTF-8 byte offset into it, where the original uses
// UTF-16 code-unit indices. Every visible effect is identical because all movement is measured in
// grapheme clusters, never in code units; only the integers differ, and they never leave this file.
//
// Bracketed paste is buffered here rather than in `stdin_buffer` because the original does it here:
// the terminal may split one paste across reads, and the end marker can share a chunk with regular
// input that still has to be typed after the paste is inserted.

use crate::component::{
    CURSOR_MARKER, Component, MouseButton, MouseEvent, MouseEventType, MouseResult,
    render_fake_cursor,
};
use crate::history::{KillDirection, KillRing, UndoStack};
use crate::keybindings::get_keybindings;
use crate::keys::decode_kitty_printable;
use crate::transform::{is_whitespace_char, slice_by_column, truncate_to_width};
use crate::width::{graphemes, visible_width};
use crate::word_navigation::{WordNavigationOptions, find_word_backward, find_word_forward};

use super::style::{Painter, TextCallback};
use std::any::Any;
use std::cell::Cell;
use std::rc::Rc;

/// Start of a bracketed paste.
const PASTE_START: &str = "\x1b[200~";
/// End of a bracketed paste; `PASTE_END.len()` is the original's magic `6`.
const PASTE_END: &str = "\x1b[201~";

/// Construction options for [`Input`].
#[derive(Clone)]
pub struct InputOptions {
    /// Text before the value, `"> "` by default.
    pub prompt: String,
    /// Text shown in place of an empty value.
    pub placeholder: String,
    /// Painter for the placeholder, so it can be drawn dimmed.
    pub placeholder_style: Painter,
}

impl Default for InputOptions {
    fn default() -> Self {
        Self {
            prompt: "> ".to_string(),
            placeholder: String::new(),
            placeholder_style: Rc::new(|text| text.to_string()),
        }
    }
}

/// One undo point.
#[derive(Clone)]
struct InputState {
    value: String,
    cursor: usize,
}

/// The last editing action, used to coalesce typing into one undo unit and to decide whether a
/// second kill joins the previous one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastAction {
    Kill,
    Yank,
    TypeWord,
}

/// A focusable single-line input.
pub struct Input {
    value: String,
    /// Byte offset into `value`, always on a char boundary.
    cursor: usize,
    prompt: String,
    placeholder: String,
    placeholder_style: Painter,
    /// Column of `value` that the first rendered cell came from, for mouse placement.
    ///
    /// A `Cell` because `render` takes `&self` but must record the column the last frame started
    /// at, exactly as the original's `render` assigns the field for `handleMouse` to read.
    rendered_start_column: Cell<usize>,
    /// Called with the value when the submit binding is pressed.
    pub on_submit: Option<TextCallback>,
    /// Called when the cancel binding is pressed.
    pub on_escape: Option<Box<dyn FnMut()>>,
    focused: bool,
    paste_buffer: String,
    is_in_paste: bool,
    kill_ring: KillRing,
    last_action: Option<LastAction>,
    undo_stack: UndoStack<InputState>,
}

impl Input {
    /// An input with the given options.
    pub fn new(options: InputOptions) -> Self {
        Self {
            value: String::new(),
            cursor: 0,
            prompt: options.prompt,
            placeholder: options.placeholder,
            placeholder_style: options.placeholder_style,
            rendered_start_column: Cell::new(0),
            on_submit: None,
            on_escape: None,
            focused: false,
            paste_buffer: String::new(),
            is_in_paste: false,
            kill_ring: KillRing::new(),
            last_action: None,
            undo_stack: UndoStack::new(),
        }
    }

    /// The current value.
    pub fn value(&self) -> &str {
        &self.value
    }

    /// The cursor as a byte offset into [`Self::value`].
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Replace the value, keeping the cursor inside it.
    pub fn set_value(&mut self, value: impl Into<String>) {
        self.value = value.into();
        self.cursor = self.cursor.min(self.value.len());
        self.reset_cursor_to_boundary();
    }

    /// Process one chunk of terminal input.
    pub fn process_input(&mut self, data: &str) {
        let stripped;
        let mut data = data;

        if data.contains(PASTE_START) {
            self.is_in_paste = true;
            self.paste_buffer.clear();
            stripped = data.replacen(PASTE_START, "", 1);
            data = &stripped;
        }

        if self.is_in_paste {
            self.paste_buffer.push_str(data);
            if let Some(end_index) = self.paste_buffer.find(PASTE_END) {
                let paste_content = self.paste_buffer[..end_index].to_string();
                self.handle_paste(&paste_content);
                self.is_in_paste = false;
                let remaining = self.paste_buffer[end_index + PASTE_END.len()..].to_string();
                self.paste_buffer.clear();
                if !remaining.is_empty() {
                    self.process_input(&remaining);
                }
            }
            return;
        }

        let kb = get_keybindings();

        if kb.matches(data, "tui.select.cancel") {
            if let Some(on_escape) = self.on_escape.as_mut() {
                on_escape();
            }
            return;
        }
        if kb.matches(data, "tui.editor.undo") {
            self.undo();
            return;
        }
        // A bare newline submits even when the submit binding was rebound: pastes are stripped of
        // newlines, so a real `\n` can only come from the Enter key.
        if kb.matches(data, "tui.input.submit") || data == "\n" {
            if let Some(on_submit) = self.on_submit.as_mut() {
                on_submit(&self.value);
            }
            return;
        }
        if kb.matches(data, "tui.editor.deleteCharBackward") {
            self.handle_backspace();
            return;
        }
        if kb.matches(data, "tui.editor.deleteCharForward") {
            self.handle_forward_delete();
            return;
        }
        if kb.matches(data, "tui.editor.deleteWordBackward") {
            self.delete_word_backwards();
            return;
        }
        if kb.matches(data, "tui.editor.deleteWordForward") {
            self.delete_word_forward();
            return;
        }
        if kb.matches(data, "tui.editor.deleteToLineStart") {
            self.delete_to_line_start();
            return;
        }
        if kb.matches(data, "tui.editor.deleteToLineEnd") {
            self.delete_to_line_end();
            return;
        }
        if kb.matches(data, "tui.editor.yank") {
            self.yank();
            return;
        }
        if kb.matches(data, "tui.editor.yankPop") {
            self.yank_pop();
            return;
        }
        if kb.matches(data, "tui.editor.cursorLeft") {
            self.last_action = None;
            if self.cursor > 0 {
                let length = graphemes(&self.value[..self.cursor])
                    .last()
                    .map(|segment| segment.len())
                    .unwrap_or(1);
                self.cursor -= length;
            }
            return;
        }
        if kb.matches(data, "tui.editor.cursorRight") {
            self.last_action = None;
            if self.cursor < self.value.len() {
                let length = graphemes(&self.value[self.cursor..])
                    .first()
                    .map(|segment| segment.len())
                    .unwrap_or(1);
                self.cursor += length;
            }
            return;
        }
        if kb.matches(data, "tui.editor.cursorLineStart") {
            self.last_action = None;
            self.cursor = 0;
            return;
        }
        if kb.matches(data, "tui.editor.cursorLineEnd") {
            self.last_action = None;
            self.cursor = self.value.len();
            return;
        }
        if kb.matches(data, "tui.editor.cursorWordLeft") {
            self.move_word_backwards();
            return;
        }
        if kb.matches(data, "tui.editor.cursorWordRight") {
            self.move_word_forwards();
            return;
        }

        // Kitty CSI-u printable characters carry an ESC, so they must be decoded before the
        // control-character filter rejects the sequence.
        if let Some(printable) = decode_kitty_printable(data) {
            self.insert_character(&printable);
            return;
        }

        let has_control = data
            .chars()
            .any(|ch| ch < '\u{20}' || ch == '\u{7f}' || ('\u{80}'..='\u{9f}').contains(&ch));
        if !has_control {
            self.insert_character(data);
        }
    }

    fn insert_character(&mut self, text: &str) {
        // Consecutive word characters form one undo unit, as in the original.
        let starts_word_unit = text.chars().next().is_some_and(is_whitespace_char)
            || self.last_action != Some(LastAction::TypeWord);
        if starts_word_unit {
            self.push_undo();
        }
        self.last_action = Some(LastAction::TypeWord);
        self.value.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn handle_backspace(&mut self) {
        self.last_action = None;
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        let length = graphemes(&self.value[..self.cursor])
            .last()
            .map(|segment| segment.len())
            .unwrap_or(1);
        self.value
            .replace_range(self.cursor - length..self.cursor, "");
        self.cursor -= length;
    }

    fn handle_forward_delete(&mut self) {
        self.last_action = None;
        if self.cursor >= self.value.len() {
            return;
        }
        self.push_undo();
        let length = graphemes(&self.value[self.cursor..])
            .first()
            .map(|segment| segment.len())
            .unwrap_or(1);
        self.value
            .replace_range(self.cursor..self.cursor + length, "");
    }

    fn delete_to_line_start(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        let deleted = self.value[..self.cursor].to_string();
        self.kill_ring.push(
            &deleted,
            KillDirection::Backward,
            self.last_action == Some(LastAction::Kill),
        );
        self.last_action = Some(LastAction::Kill);
        self.value.drain(..self.cursor);
        self.cursor = 0;
    }

    fn delete_to_line_end(&mut self) {
        if self.cursor >= self.value.len() {
            return;
        }
        self.push_undo();
        let deleted = self.value[self.cursor..].to_string();
        self.kill_ring.push(
            &deleted,
            KillDirection::Forward,
            self.last_action == Some(LastAction::Kill),
        );
        self.last_action = Some(LastAction::Kill);
        self.value.truncate(self.cursor);
    }

    fn delete_word_backwards(&mut self) {
        if self.cursor == 0 {
            return;
        }
        // Captured before moving: the movement clears `last_action`.
        let was_kill = self.last_action == Some(LastAction::Kill);
        self.push_undo();

        let old_cursor = self.cursor;
        self.move_word_backwards();
        let delete_from = self.cursor;
        self.cursor = old_cursor;

        let deleted = self.value[delete_from..self.cursor].to_string();
        self.kill_ring
            .push(&deleted, KillDirection::Backward, was_kill);
        self.last_action = Some(LastAction::Kill);

        self.value.replace_range(delete_from..self.cursor, "");
        self.cursor = delete_from;
    }

    fn delete_word_forward(&mut self) {
        if self.cursor >= self.value.len() {
            return;
        }
        let was_kill = self.last_action == Some(LastAction::Kill);
        self.push_undo();

        let old_cursor = self.cursor;
        self.move_word_forwards();
        let delete_to = self.cursor;
        self.cursor = old_cursor;

        let deleted = self.value[self.cursor..delete_to].to_string();
        self.kill_ring
            .push(&deleted, KillDirection::Forward, was_kill);
        self.last_action = Some(LastAction::Kill);

        self.value.replace_range(self.cursor..delete_to, "");
    }

    fn yank(&mut self) {
        let Some(text) = self.kill_ring.peek().map(str::to_string) else {
            return;
        };
        self.push_undo();
        self.value.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.last_action = Some(LastAction::Yank);
    }

    fn yank_pop(&mut self) {
        if self.last_action != Some(LastAction::Yank) || self.kill_ring.len() <= 1 {
            return;
        }
        self.push_undo();

        // Remove the previous yank, which is still the newest ring entry before the rotation.
        let previous = self.kill_ring.peek().unwrap_or("").to_string();
        let start = self.cursor.saturating_sub(previous.len());
        self.value.replace_range(start..self.cursor, "");
        self.cursor = start;

        self.kill_ring.rotate();
        let text = self.kill_ring.peek().unwrap_or("").to_string();
        self.value.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.last_action = Some(LastAction::Yank);
    }

    fn push_undo(&mut self) {
        let state = InputState {
            value: self.value.clone(),
            cursor: self.cursor,
        };
        self.undo_stack.push(&state);
    }

    fn undo(&mut self) {
        let Some(snapshot) = self.undo_stack.pop() else {
            return;
        };
        self.value = snapshot.value;
        self.cursor = snapshot.cursor;
        self.last_action = None;
    }

    fn move_word_backwards(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.last_action = None;
        self.cursor =
            find_word_backward(&self.value, self.cursor, &WordNavigationOptions::default());
    }

    fn move_word_forwards(&mut self) {
        if self.cursor >= self.value.len() {
            return;
        }
        self.last_action = None;
        self.cursor =
            find_word_forward(&self.value, self.cursor, &WordNavigationOptions::default());
    }

    fn handle_paste(&mut self, pasted: &str) {
        self.last_action = None;
        self.push_undo();
        let clean = pasted
            .replace("\r\n", "")
            .replace(['\r', '\n'], "")
            .replace('\t', "    ");
        self.value.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
    }

    /// Clamp the cursor onto a char boundary after an external `set_value`.
    fn reset_cursor_to_boundary(&mut self) {
        while self.cursor > 0 && !self.value.is_char_boundary(self.cursor) {
            self.cursor -= 1;
        }
    }

    /// Byte offset in `visible` where display column `column` starts.
    ///
    /// Both inputs are slices of the same source starting at the same column, so the byte length of
    /// the prefix is also the offset of the cursor inside `visible`.
    fn cursor_offset_in(
        value: &str,
        start_column: usize,
        visible: &str,
        cursor_column: usize,
    ) -> usize {
        let before = slice_by_column(
            value,
            start_column,
            cursor_column.saturating_sub(start_column),
            true,
        );
        let mut offset = before.len().min(visible.len());
        while offset > 0 && !visible.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    }
}

impl Default for Input {
    fn default() -> Self {
        Self::new(InputOptions::default())
    }
}

impl Component for Input {
    fn render(&self, width: usize) -> Vec<String> {
        let available_width = width as isize - visible_width(&self.prompt) as isize;
        if available_width <= 0 {
            return vec![truncate_to_width(&self.prompt, width, "", false)];
        }
        let available_width = available_width as usize;

        if self.value.is_empty() && !self.placeholder.is_empty() {
            let placeholder = truncate_to_width(&self.placeholder, available_width, "", false);
            let at_cursor = graphemes(&placeholder).first().copied().unwrap_or(" ");
            // `slice` past the end yields "" in the original; `get` does the same here.
            let after_cursor = placeholder.get(at_cursor.len()..).unwrap_or("");
            let marker = if self.focused { CURSOR_MARKER } else { "" };
            let cursor_char = render_fake_cursor(&(self.placeholder_style)(at_cursor));
            let text_with_cursor = format!(
                "{marker}{cursor_char}{}",
                (self.placeholder_style)(after_cursor)
            );
            let padding =
                " ".repeat(available_width.saturating_sub(visible_width(&text_with_cursor)));
            return vec![format!("{}{text_with_cursor}{padding}", self.prompt)];
        }

        let visible_text;
        let mut cursor_display;
        self.rendered_start_column.set(0);
        let total_width = visible_width(&self.value);

        if total_width < available_width {
            visible_text = self.value.clone();
            cursor_display = self.cursor;
        } else {
            // Reserve one column for the cursor when it sits at the end.
            let scroll_width = if self.cursor == self.value.len() {
                available_width - 1
            } else {
                available_width
            };
            let cursor_column = visible_width(&self.value[..self.cursor]);

            if scroll_width == 0 {
                visible_text = String::new();
                cursor_display = 0;
            } else {
                let half_width = scroll_width / 2;
                let start_column = if cursor_column < half_width {
                    0
                } else if cursor_column as isize > total_width as isize - half_width as isize {
                    total_width.saturating_sub(scroll_width)
                } else {
                    cursor_column.saturating_sub(half_width)
                };
                self.rendered_start_column.set(start_column);
                visible_text = slice_by_column(&self.value, start_column, scroll_width, true);
                cursor_display =
                    Self::cursor_offset_in(&self.value, start_column, &visible_text, cursor_column);
            }
        }
        if cursor_display > visible_text.len() {
            cursor_display = visible_text.len();
        }

        let at_cursor = graphemes(&visible_text[cursor_display..])
            .first()
            .copied()
            .unwrap_or(" ");
        let before_cursor = &visible_text[..cursor_display];
        let after_cursor = visible_text
            .get(cursor_display + at_cursor.len()..)
            .unwrap_or("");
        let marker = if self.focused { CURSOR_MARKER } else { "" };
        let text_with_cursor = format!(
            "{before_cursor}{marker}{}{after_cursor}",
            render_fake_cursor(at_cursor)
        );
        let padding = " ".repeat(available_width.saturating_sub(visible_width(&text_with_cursor)));

        vec![format!("{}{text_with_cursor}{padding}", self.prompt)]
    }

    fn handle_input(&mut self, data: &str) {
        self.process_input(data);
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        if event.kind != MouseEventType::Press || event.button != MouseButton::Left || event.y != 0
        {
            return MouseResult::ignored();
        }
        let visible_column = (event.x - 2).max(0) as usize;
        let target_column = self.rendered_start_column.get() + visible_column;

        let mut current_column = 0usize;
        self.cursor = self.value.len();
        let mut offset = 0usize;
        for segment in graphemes(&self.value) {
            let next_column = current_column + visible_width(segment);
            if target_column < next_column {
                self.cursor = offset;
                break;
            }
            current_column = next_column;
            offset += segment.len();
        }
        self.last_action = None;
        MouseResult::handled()
    }

    fn invalidate(&mut self) {}

    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}
