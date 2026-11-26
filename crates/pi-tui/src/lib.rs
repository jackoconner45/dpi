// A terminal UI framework, ported from `@earendil-works/pi-tui`.
//
// The original is a differential renderer: it keeps the previous frame and repaints only the lines
// that changed, inside synchronized-output markers. That makes byte-identical output a real
// requirement rather than a nicety, because a one-byte disagreement changes which lines the next
// frame repaints. Every module here is verified against golden values extracted from the original
// TypeScript, and `docs/PLAN.md` describes how that harness works.

pub mod ansi;
pub mod component;
pub mod layout_node;
pub mod overlay;
pub mod raw_mode;
pub mod stack;
pub mod stdin_buffer;
pub mod terminal;
pub mod unicode;
pub mod width;

pub use ansi::{
    AnsiCode, AnsiCodeTracker, Osc8Terminator, ansi_code_len, extract_ansi_code,
    get_active_background_ansi, get_osc8_link_at_column, hyperlink, strip_terminal_sequences,
    update_tracker_from_text,
};
pub use component::{
    Bounds, CURSOR_MARKER, Component, FAKE_CURSOR_END, FAKE_CURSOR_START, MouseButton, MouseEvent,
    MouseEventType, MouseResult, SharedComponent, render_fake_cursor,
};
pub use layout_node::{LayoutNode, LayoutViewport, StackAlign, StackEntry, StackNode};
pub use overlay::{OverlayAnchor, OverlayGeometry, OverlayLayout, OverlayMargin, SizeValue};
pub use stack::allocate_stack_sizes;
pub use stdin_buffer::{StdinBuffer, StdinEvent};
pub use terminal::{
    ProcessTerminal, ProgramStatus, Terminal, VirtualTerminal, program_status, terminal_size,
};
pub use width::{grapheme_width, graphemes, is_printable_ascii, visible_width};
