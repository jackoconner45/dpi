// A terminal UI framework, ported from `@earendil-works/pi-tui`.
//
// The original is a differential renderer: it keeps the previous frame and repaints only the lines
// that changed, inside synchronized-output markers. That makes byte-identical output a real
// requirement rather than a nicety, because a one-byte disagreement changes which lines the next
// frame repaints. Every module here is verified against golden values extracted from the original
// TypeScript, and `docs/PLAN.md` describes how that harness works.

pub mod ansi;
pub mod autocomplete;
pub mod base64;
pub mod colors;
pub mod component;
pub mod components;
pub mod composite;
pub mod fuzzy;
pub mod history;
pub mod js_number;
pub mod js_string;
pub mod keybindings;
pub mod keys;
pub mod latex;
pub mod layout;
pub mod layout_node;
pub mod oklab;
pub mod overlay;
pub mod program_resume;
pub mod program_status;
pub mod raw_mode;
pub mod render_handle;
pub mod render_oracle;
pub mod sha256;
pub mod stack;
pub mod stdin_buffer;
pub mod terminal;
pub mod terminal_colors;
pub mod terminal_image;
pub mod transform;
pub mod tui;
pub mod tui_alt_screen;
pub mod tui_main_screen;
pub mod unicode;
pub mod width;
pub mod word_navigation;

pub use ansi::{
    AnsiCode, AnsiCodeTracker, Osc8Terminator, ansi_code_len, extract_ansi_code,
    get_active_background_ansi, get_osc8_link_at_column, hyperlink, strip_terminal_sequences,
    update_tracker_from_text,
};
pub use autocomplete::{
    ArgumentCompletions, AutocompleteItem, AutocompleteProvider, AutocompleteSuggestions,
    CombinedAutocompleteProvider, CommandEntry, CompletionResult, FdFileSearch, FileSearch,
    PathPrefix, SearchEntry, SearchRequest, SlashCommand, is_autocomplete_separator,
    locale_compare,
};
pub use base64::base64_encode;
pub use colors::{
    Color, ColorMixSpace, OkhslChannels, OklchChannels, TerminalColorMode, TextAttributes,
    TextStyle, background_ansi, color_to_hex, color_to_okhsl, color_to_oklch, color_to_rgb,
    foreground_ansi, indexed_color, mix_colors, okhsl_color, oklch_color, parse_color,
    parse_color_index, rgb_color, style_text, style_text_with_ansi,
};
pub use component::{
    Bounds, CURSOR_MARKER, Component, FAKE_CURSOR_END, FAKE_CURSOR_START, MouseButton, MouseEvent,
    MouseEventType, MouseResult, SharedComponent, render_fake_cursor,
};
pub use js_number::{js_hypot, js_max, js_min, js_number_to_string, js_round};
pub use js_string::{is_control, trim as js_trim};
pub use keybindings::{
    Keybinding, KeybindingConflict, KeybindingDefinition, KeybindingDefinitions, KeybindingsConfig,
    KeybindingsManager, get_keybindings, get_select_page_index, set_keybindings, tui_keybindings,
};
pub use keys::{
    Key, KeyEventType, KeyId, Modifiers, decode_kitty_printable, decode_printable_key,
    is_key_release, is_key_repeat, is_kitty_protocol_active, matches_key, parse_key,
    parse_key_string, set_kitty_protocol_active,
};
pub use layout_node::{LayoutNode, LayoutViewport, StackAlign, StackEntry, StackNode};
pub use oklab::{
    CHANNEL_EPSILON, Vector, linear_srgb_to_rgb, okhsl_to_rgb, oklab_to_linear_srgb,
    oklab_to_okhsl_lightness, rgb_to_okhsl, rgb_to_oklab,
};
pub use overlay::{OverlayAnchor, OverlayGeometry, OverlayLayout, OverlayMargin, SizeValue};
pub use program_resume::{
    PROGRAM_RESUME_TOKEN_ENV, ProgramResumeCommand, ProgramResumeSender, format_program_resume,
    format_program_resume_clear, take_program_resume_token,
};
pub use program_status::{
    BlockedKind, PROGRAM_STATUS_QUERY, ProgramState, ProgramStatus, format_program_status,
    is_program_status_reply,
};
pub use render_handle::RenderHandle;
pub use sha256::{sha256, sha256_hex};
pub use stack::allocate_stack_sizes;
pub use stdin_buffer::{StdinBuffer, StdinEvent};
pub use terminal::{ProcessTerminal, Terminal, VirtualTerminal, terminal_size};
pub use terminal_colors::{
    OscColorResponse, OscColorTarget, RgbColor, TerminalColorScheme, TerminalColors,
    parse_osc_color_response, parse_terminal_color_scheme_report,
};
pub use terminal_image::{
    CellSize, ImageLineExtent, ImageProtocol, KittyImageMetadata, TerminalCapabilities,
    delete_all_kitty_images, delete_all_kitty_placements, delete_kitty_image,
    get_image_line_extent, get_kitty_image_placement_rows, get_max_kitty_image_rows, is_image_line,
    register_kitty_image_metadata, strip_image_sequences,
};
pub use transform::{
    PUNCTUATION_CHARS, Segments, SliceWithWidth, apply_background_to_line, extract_segments,
    get_grapheme_cell_range, is_punctuation_char, is_whitespace_char, normalize_terminal_output,
    replace_control_characters, slice_by_column, slice_with_width, truncate_to_width,
    wrap_text_with_ansi,
};
pub use tui::{
    BoundedWriter, CursorPos, InputListener, InputListenerResult, MIN_RENDER_INTERVAL,
    OverlayHandle, OverlayOps, OverlayUnfocusOptions, Screen, StopOptions, TuiBase, TuiMode, Waker,
    Wakeup,
};
pub use tui_alt_screen::{AltScreen, TuiAltScreen};
pub use tui_main_screen::{MainScreen, MainScreenRenderState, TuiMainScreen};
pub use width::{grapheme_width, graphemes, is_printable_ascii, visible_width};
