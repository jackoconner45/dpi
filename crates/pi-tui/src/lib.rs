// Layout-free text measurement primitives, ported from packages/tui/src/utils.ts.
//
// Every renderer measures and slices text through these, so they are kept exact: the differential
// renderer compares rendered lines byte for byte against the previous frame, and a one-cell
// disagreement changes what is repainted.

pub mod ansi;
pub mod raw_mode;
pub mod terminal;
pub mod unicode;
pub mod width;

pub use ansi::{
    AnsiCode, AnsiCodeTracker, Osc8Terminator, ansi_code_len, extract_ansi_code,
    get_active_background_ansi, get_osc8_link_at_column, hyperlink, strip_terminal_sequences,
    update_tracker_from_text,
};
pub use width::{grapheme_width, graphemes, is_printable_ascii, visible_width};
