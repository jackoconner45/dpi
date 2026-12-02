// A terminal UI framework, ported from `@earendil-works/pi-tui`.
//
// The original is a differential renderer: it keeps the previous frame and repaints only the lines
// that changed, inside synchronized-output markers. That makes byte-identical output a real
// requirement rather than a nicety, because a one-byte disagreement changes which lines the next
// frame repaints. Every module here is verified against golden values extracted from the original
// TypeScript, and `docs/PLAN.md` describes how that harness works.
//
// The re-export sections below mirror `packages/tui/src/index.ts` in its order, so a reader can
// compare the two package surfaces side by side. One section has no Rust equivalent - the Node
// native addon - and it is named in the comment block at the end rather than stubbed.

pub mod alt_screen_search;
pub mod ansi;
pub mod autocomplete;
pub mod base64;
pub mod clipboard;
pub mod colors;
pub mod component;
pub mod components;
pub mod composite;
pub mod fuzzy;
pub mod history;
pub mod home;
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
pub mod terminal_color_query;
pub mod terminal_colors;
pub mod terminal_image;
pub mod transform;
pub mod tui;
pub mod tui_alt_screen;
pub mod tui_main_screen;
pub mod unicode;
pub mod wheel_scroll;
pub mod width;
pub mod word_navigation;

// Markdown tokens
//
// `index.ts` first re-exports `Marked`, `Token` and `Tokens` from the `marked` package. The port
// of marked lives in the `dpi-tui-marked` crate, which is a separate public surface: re-exporting
// it here would make every model type part of this crate's API and its semver. Consumers that
// need the token tree depend on `dpi-tui-marked` directly.
pub use dpi_tui_marked::{Token, TokenTree};

// Autocomplete support
pub use autocomplete::{
    ArgumentCompletions, AutocompleteItem, AutocompleteProvider, AutocompleteSuggestions,
    CombinedAutocompleteProvider, CommandEntry, CompletionResult, FdFileSearch, FileSearch,
    PathPrefix, SearchEntry, SearchRequest, SlashCommand, is_autocomplete_separator,
    locale_compare,
};

// Colors and styling
//
// `IndexedColor`, `RgbColorValue` and `OklchColorValue` are the original's variant interfaces; here
// they are the [`colors::Color`] enum's variants and [`terminal_colors::RgbColor`].
pub use colors::{
    Color, ColorMixSpace, OkhslChannels, OklchChannels, TerminalColorMode, TextAttributes,
    TextStyle, background_ansi, color_to_hex, color_to_okhsl, color_to_oklch, color_to_rgb,
    foreground_ansi, indexed_color, mix_colors, okhsl_color, oklch_color, parse_color,
    parse_color_index, rgb_color, style_text, style_text_with_ansi,
};

// Components
//
// Not named in `index.ts`, which keeps the alternate-screen flash private to the renderer; it is
// exported here because it is a component a host can mount, and the port's version is
// independently testable.
//
// `StackChild`, `StackEntryOptions` and `StackOptions` are [`layout_node::StackEntry`] and its
// fields plus the `gap` and `align` arguments of [`components::basic::VStack::new`] and
// [`components::basic::HStack::new`]. `LoaderIndicatorOptions` is [`components::loader::LoaderIndicator`],
// `ScrollViewScrollToOptions` is [`components::scroll_view::ScrollToOptions`],
// `SelectListTruncatePrimaryContext` is [`components::select_list::TruncatePrimaryContext`], and
// `SelectListTheme`/`SettingsListTheme` are per-element painter structs rather than
// functions-in-an-object, because a Rust struct cannot carry methods a caller overrides.
pub use components::alt_screen_flash::AltScreenFlash;
pub use components::basic::{Box, Container, HStack, Spacer, Text, TruncatedText, VStack};
pub use components::cancellable_loader::CancellableLoader;
pub use components::editor::{Editor, EditorOptions, EditorTheme};
// `set_image_transcoder` is the original's `setImageTranscoder`: a host with an image decoder
// registers one converter for non-PNG payloads and every image converts through it, with the
// original's 32-entry result cache. `Image::set_png_data` remains the per-instance seam.
pub use components::image::{
    Image, ImageOptions, ImageTheme, ImageTranscoder, set_image_transcoder,
};
pub use components::input::{Input, InputOptions};
pub use components::loader::{Loader, LoaderIndicator};
pub use components::markdown::{DefaultTextStyle, Markdown, MarkdownOptions, MarkdownTheme};
pub use components::mouse_region::{MouseRegion, MouseRegionHandler};
pub use components::scroll_view::{
    ScrollFollow, ScrollToOptions, ScrollView, ScrollViewOptions, ScrollViewScrollbar,
};
pub use components::select_list::{
    SelectItem, SelectList, SelectListLayoutOptions, SelectListTheme, TruncatePrimaryContext,
};
pub use components::settings_list::{SettingItem, SettingsList, SettingsListTheme};

// Editor component interface (for custom editors)
pub use components::editor_component::EditorComponent;

// Fuzzy matching
pub use fuzzy::{FuzzyMatch, fuzzy_filter, fuzzy_match};

// Keybindings
//
// `Keybindings` is the original's closed set of action ids, which it extends by declaration merging
// from downstream packages. Rust has no declaration merging, so the ids stay plain strings and
// [`KeybindingsConfig`] carries a caller's bindings for them.
//
// `TUI_KEYBINDINGS` is [`tui_keybindings`], a function rather than a constant because a Rust `const`
// cannot hold the parsed [`KeyId`]s; it returns the original's 47 entries in order.
pub use keybindings::{
    Keybinding, KeybindingConflict, KeybindingDefinition, KeybindingDefinitions, KeybindingsConfig,
    KeybindingsManager, get_keybindings, get_select_page_index, set_keybindings, tui_keybindings,
};

// Keyboard input handling
pub use keys::{
    Key, KeyEventType, KeyId, Modifiers, decode_kitty_printable, decode_printable_key,
    is_key_release, is_key_repeat, is_kitty_protocol_active, matches_key, parse_key,
    parse_key_string, set_kitty_protocol_active,
};

// LaTeX rendering
pub use latex::{RenderLatexOptions, render_latex, render_latex_with_options};

// Native platform integration
//
// The original resolves a compiled N-API addon (`native-platform.ts`, `native-modifiers.ts`,
// `native-module-path.ts`) for the system clipboard and the platform's modifier-key state. A
// pure-Rust crate has no addon to load, so `getNativeClipboard` is [`native_clipboard`]: it answers
// with the command-backed implementation for Linux, macOS and Windows as a [`NativeClipboard`]
// trait object, and `None` where the module implements no platform, which is the original's
// `undefined`. Its three-way read result is preserved exactly ([`ClipboardContent`]), and a caller
// with a better source implements the trait; the headless [`NoClipboard`] reports everything as
// unavailable. Modifier state is not a library concern here: it travels with each input event, so
// `isNativeModifierPressed` has no equivalent to port. `oklabToOkhslLightness` is exported from
// `crate::oklab`.
pub use clipboard::{
    ClipboardContent, ClipboardError, NativeClipboard, NoClipboard, native_clipboard,
};

// Program resume reporting (OSC 7577)
//
// The token handoff is a function here rather than a class: `takeProgramResumeToken` reads and
// removes the plugin-launch token, and [`program_resume::take_program_resume_token`] takes the
// environment as an argument so a test can supply one.
pub use program_resume::{
    PROGRAM_RESUME_TOKEN_ENV, ProgramResumeCommand, ProgramResumeSender, format_program_resume,
    format_program_resume_clear, take_program_resume_token,
};

// Program status reporting (OSC 7501)
pub use program_status::{
    BlockedKind, PROGRAM_STATUS_QUERY, ProgramState, ProgramStatus, format_program_status,
    is_program_status_reply,
};

// Input buffering for batch splitting
//
// `StdinBufferEventMap` and `StdinBufferOptions` have no analogue: the first is the typed-event
// map of Node's `EventEmitter`, and the buffer here is polled through `process`/`timeout_ms`
// instead of emitting events, with the timeouts set by `with_timeouts`.
pub use stdin_buffer::{StdinBuffer, StdinEvent};

// Terminal interface and implementations
//
// `isAppleTerminalSession` and the Shift+Enter rewrite it feeds are ported: the original turns a bare
// CR into the CSI-u modified-Enter form on Apple Terminal and the Windows console, where the terminal
// itself cannot report the modifier. The platform probe is a function parameter here, so a caller
// passes what it knows instead of the library reading the environment.
pub use terminal::{
    NATIVE_SHIFT_ENTER_SEQUENCE, ProcessTerminal, Terminal, VirtualTerminal,
    is_apple_terminal_session, normalize_apple_terminal_input, normalize_native_shift_enter_input,
    refresh_terminal_dimensions, terminal_size,
};

// Terminal colors
//
// The colour query's Promise becomes a host-driven state machine, like the stdin buffer: `start`
// returns the bytes to write, `consume` takes the replies, and `is_due`/`finish` take the clock.
pub use terminal_color_query::{
    ColorReplyOutcome, TERMINAL_COLOR_REPLY_COUNT, TERMINAL_PALETTE_SIZE, TerminalColorQuery,
    TerminalColorReplies, terminal_color_query,
};
pub use terminal_colors::{
    OscColorResponse, OscColorTarget, RgbColor, TerminalColorScheme, TerminalColors,
    parse_osc_color_response, parse_terminal_color_scheme_report,
};

// Terminal image support
//
// `CellDimensions` is [`terminal_image::CellSize`] here, because it measures one cell rather than
// describing the dimensions of an image. `getCellDimensions`/`setCellDimensions` are `cell_size`/
// `set_cell_dimensions`, and `getCapabilities`/`detectCapabilities` keep their meaning under the
// shorter names `capabilities`/`detect_capabilities`.
pub use terminal_image::{
    CapabilityOverrides, CellSize, ImageCellSize, ImageDimensions, ImageLineExtent, ImageProtocol,
    ImageRenderOptions, Iterm2Dimension, Iterm2EncodeOptions, KittyEncodeOptions,
    KittyImageMetadata, KittyImagePlacement, RenderedImage, TerminalCapabilities,
    allocate_image_id, calculate_image_cell_size, calculate_image_rows, capabilities, cell_size,
    crop_kitty_image_line, delete_all_kitty_images, delete_all_kitty_placements,
    delete_kitty_image, detect_capabilities, detect_capabilities_from_environment,
    detect_capabilities_from_process, encode_iterm2, encode_kitty, get_gif_dimensions,
    get_image_dimensions, get_image_line_extent, get_jpeg_dimensions, get_kitty_image_placement,
    get_kitty_image_placement_rows, get_max_kitty_image_rows, get_png_dimensions,
    get_terminal_color_mode, get_terminal_color_mode_for, get_webp_dimensions, image_fallback,
    is_image_line, kitty_image_metadata, path_to_file_url, probe_tmux_hyperlinks,
    register_kitty_image_metadata, render_image, reset_capabilities_cache, set_capabilities,
    set_capability_overrides, set_cell_dimensions, shorten_image_path, strip_image_sequences,
};

// TUI
//
// The original's `TUI`, `Container`, `Focusable`, `TuiMouseEvent*` and `TuiStopOptions` are the
// `TuiBase`, [`components::basic::Container`], `Component::is_focusable`,
// [`component::MouseEvent`] and [`tui::StopOptions`] shapes here. `compositeTuiLine` is
// [`composite::composite_line`]. `isViewportTUI` is a mode test ([`tui::TuiBase::mode`] against
// [`tui::TuiMode::Fullscreen`]) rather than a brand property, because the two renderer types are
// distinct in Rust. `OverlayBounds` and `OverlayOptions` are [`component::Bounds`] and
// [`overlay::OverlayGeometry`].
//
// The rest of the mouse and input shapes map one to one and keep the original's fields:
// `TuiMouseButton` is [`component::MouseButton`], `TuiMouseEventType` is
// [`component::MouseEventType`], `TuiMouseEventResult` is [`component::MouseResult`] (its `render`
// flag is called `changed`), `TuiInputListener`/`TuiInputListenerResult` are
// [`tui::InputListener`]/[`tui::InputListenerResult`], and `TuiMainScreenRenderState` is
// [`tui_main_screen::MainScreenRenderState`]. `TuiAltScreenOptions` is
// [`tui_alt_screen::AltScreenOptions`], one field per original entry. `ViewportTUI` is the concrete
// [`tui_alt_screen::TuiAltScreen`]: in the original it is an interface the fullscreen class
// implements, and here the fullscreen type is the only implementor, so the type is the capability.
pub use component::{
    Bounds, CURSOR_MARKER, Component, FAKE_CURSOR_END, FAKE_CURSOR_START, MouseButton, MouseEvent,
    MouseEventType, MouseResult, SharedComponent, render_fake_cursor,
};
pub use composite::composite_line;
pub use overlay::{OverlayAnchor, OverlayGeometry, OverlayLayout, OverlayMargin, SizeValue};
pub use tui::{
    BoundedWriter, CursorPos, InputListener, InputListenerResult, MIN_RENDER_INTERVAL,
    OverlayHandle, OverlayOps, OverlayUnfocusOptions, Screen, StopOptions, TuiBase, TuiMode, Waker,
    Wakeup,
};
pub use tui_alt_screen::{AltScreen, AltScreenOptions, TuiAltScreen};
pub use tui_main_screen::{MainScreen, MainScreenRenderState, TuiMainScreen};

// Transcript search (alternate screen)
//
// Not named in `index.ts`, which exports no search API: the component and the index are reached
// through `TuiAltScreen` alone. They are exported here because the port keeps the selection and
// scroll-to-match arithmetic as free functions rather than methods on the renderer, so a caller
// that mounts the search box itself needs them.
pub use alt_screen_search::{
    AltScreenSearchComponent, AltScreenSearchHighlightRange, AltScreenSearchIndex,
    AltScreenSearchMatch, AltScreenSearchResult, AltScreenSearchSegment, AltScreenSearchSelection,
    AltScreenSearchSelectionMode, find_alt_screen_search_matches, get_alt_screen_search_match_key,
    highlight_search_line, highlight_search_text, reveal_alt_screen_search_match,
    select_alt_screen_search_match,
};

// Utilities
//
// `index.ts` exports these from `utils.ts`; the port splits that file into `width`, `transform`,
// `ansi` and `composite`, so each item comes from where it is implemented.
pub use ansi::{
    AnsiCode, AnsiCodeTracker, Osc8Terminator, ansi_code_len, extract_ansi_code,
    get_active_background_ansi, get_osc8_link_at_column, hyperlink, strip_terminal_sequences,
    update_tracker_from_text,
};
pub use transform::{
    PUNCTUATION_CHARS, Segments, SliceWithWidth, apply_background_to_line, extract_segments,
    get_grapheme_cell_range, is_punctuation_char, is_whitespace_char, normalize_terminal_output,
    replace_control_characters, slice_by_column, slice_with_width, truncate_to_width,
    wrap_text_with_ansi,
};
pub use width::{grapheme_width, graphemes, is_printable_ascii, visible_width};

// Wheel scrolling
//
// `index.ts` ends with `export type { WheelScrollLines }`, in the Utilities section, because the
// accelerator class is internal there. The port exports the accelerator too: `TuiAltScreen` takes
// one, and a caller that owns its own viewport needs the same conversion.
pub use wheel_scroll::{
    BURST_GAP_MS, GESTURE_GAP_MS, MAX_AUTO_LINES, REFERENCE_GAP_MS, WheelDirection,
    WheelEnvironment, WheelScrollAccelerator, WheelScrollLines,
};

// Port internals
//
// Not part of `index.ts`: the audited differences between the port and the original's numeric
// behaviour are asserted by the oracle tests, which reach these directly. `dpi-tui-marked` and these
// two are the only exports here without a line in `index.ts`.
pub use base64::base64_encode;
pub use oklab::{
    CHANNEL_EPSILON, Vector, linear_srgb_to_rgb, okhsl_to_rgb, oklab_to_linear_srgb, rgb_to_okhsl,
    rgb_to_oklab,
};
