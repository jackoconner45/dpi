// `/hotkeys`: every keyboard shortcut, `handleHotkeysCommand`.
//
// One markdown table per group, built from the same keybinding actions the editor dispatches. The
// keys come from the shared manager, so a user remapping in `keybindings.json` sees their own keys here;
// an unbound action renders as an empty cell, which is what the original's `keyDisplayText` does.

use crate::modes::interactive::components::keybinding_hints::key_display_text;

use super::context::{CommandSink, Dispatch, Frame};

/// The title the original gives the block.
pub const TITLE: &str = "Keyboard Shortcuts";

/// Runs `/hotkeys`.
pub fn handle(sink: &dyn CommandSink) -> Dispatch {
    sink.section(TITLE, &markdown(), Frame::Bordered);
    Dispatch::Done
}

/// The block's body.
#[must_use]
pub fn markdown() -> String {
    let new_line_note = if cfg!(target_os = "windows") {
        " (Ctrl+Enter on Windows Terminal)"
    } else {
        ""
    };
    let keys = |action: &str| key_display_text(action);
    format!(
        "\
**Navigation**
| Key | Action |
|-----|--------|
| `{cursor_up}` / `{cursor_down}` / `{cursor_left}` / `{cursor_right}` | Move cursor / browse history |
| `{cursor_word_left}` / `{cursor_word_right}` | Move by word |
| `{cursor_line_start}` | Start of line |
| `{cursor_line_end}` | End of line |
| `{jump_forward}` | Jump forward to character |
| `{jump_backward}` | Jump backward to character |
| `{page_up}` / `{page_down}` | Scroll by page |

**Editing**
| Key | Action |
|-----|--------|
| `{submit}` | Send message |
| `{new_line}` | New line{new_line_note} |
| `{delete_word_backward}` | Delete word backwards |
| `{delete_word_forward}` | Delete word forwards |
| `{delete_to_line_start}` | Delete to start of line |
| `{delete_to_line_end}` | Delete to end of line |
| `{yank}` | Paste the most-recently-deleted text |
| `{yank_pop}` | Cycle through the deleted text after pasting |
| `{undo}` | Undo |

**Other**
| Key | Action |
|-----|--------|
| `{tab}` | Path completion / accept autocomplete |
| `{cancel_autocomplete}` | Cancel autocomplete |
| `{interrupt}` | Abort streaming or running bash command |
| `{clear}` | Clear editor (first) / exit (second) |
| `{exit}` | Exit (when editor is empty) |
| `{suspend}` | Suspend to background |
| `{cycle_thinking_level}` | Cycle thinking level |
| `{cycle_model_forward}` / `{cycle_model_backward}` | Cycle models |
| `{select_model}` | Open model selector |
| `{expand_tools}` | Toggle tool output expansion |
| `{toggle_thinking}` | Toggle thinking block visibility |
| `{external_editor}` | Edit message in external editor |
| `{copy_message}` | Copy selection or last assistant message |
| `{follow_up}` | Queue follow-up message |
| `{dequeue}` | Restore queued messages |
| `{paste_image}` | Paste files on macOS, images, or text from clipboard |
| `/` | Slash commands |
| `!` | Run bash command |
| `!!` | Run bash command (excluded from context) |",
        cursor_up = keys("tui.editor.cursorUp"),
        cursor_down = keys("tui.editor.cursorDown"),
        cursor_left = keys("tui.editor.cursorLeft"),
        cursor_right = keys("tui.editor.cursorRight"),
        cursor_word_left = keys("tui.editor.cursorWordLeft"),
        cursor_word_right = keys("tui.editor.cursorWordRight"),
        cursor_line_start = keys("tui.editor.cursorLineStart"),
        cursor_line_end = keys("tui.editor.cursorLineEnd"),
        jump_forward = keys("tui.editor.jumpForward"),
        jump_backward = keys("tui.editor.jumpBackward"),
        page_up = keys("tui.editor.pageUp"),
        page_down = keys("tui.editor.pageDown"),
        submit = keys("tui.input.submit"),
        new_line = keys("tui.input.newLine"),
        delete_word_backward = keys("tui.editor.deleteWordBackward"),
        delete_word_forward = keys("tui.editor.deleteWordForward"),
        delete_to_line_start = keys("tui.editor.deleteToLineStart"),
        delete_to_line_end = keys("tui.editor.deleteToLineEnd"),
        yank = keys("tui.editor.yank"),
        yank_pop = keys("tui.editor.yankPop"),
        undo = keys("tui.editor.undo"),
        tab = keys("tui.input.tab"),
        cancel_autocomplete = keys("tui.select.cancel"),
        interrupt = keys("app.interrupt"),
        clear = keys("app.clear"),
        exit = keys("app.exit"),
        suspend = keys("app.suspend"),
        cycle_thinking_level = keys("app.thinking.cycle"),
        cycle_model_forward = keys("app.model.cycleForward"),
        cycle_model_backward = keys("app.model.cycleBackward"),
        select_model = keys("app.model.select"),
        expand_tools = keys("app.tools.expand"),
        toggle_thinking = keys("app.thinking.toggle"),
        external_editor = keys("app.editor.external"),
        copy_message = keys("app.message.copy"),
        follow_up = keys("app.message.followUp"),
        dequeue = keys("app.message.dequeue"),
        paste_image = keys("app.clipboard.pasteImage"),
    )
}
