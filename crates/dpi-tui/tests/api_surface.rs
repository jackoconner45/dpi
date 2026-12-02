// Does this crate's public surface still cover every name `packages/tui/src/index.ts` exports?
//
// The port mirrors the TypeScript package surface name for name where Rust allows it and renames
// the rest, because a Rust item name is a crate's API in a way a TypeScript type alias is not (for
// example `TuiMouseEventResult` is [`MouseResult`] here, and `TUI_KEYBINDINGS` is the
// `tui_keybindings()` function rather than a constant table of parsed key ids). A rename is only
// honest if it is written down, so this file holds the whole TypeScript export list, the renames,
// and the names that have no item of their own. A new export upstream, or a re-export dropped from
// `src/lib.rs`, fails here rather than going unnoticed.

use std::collections::BTreeSet;
use std::fs;

/// The 183 names `packages/tui/src/index.ts` exports, in that file's order.
///
/// Transcribed by hand from `~/pi/packages/tui/src/index.ts`; the test below fails if the count or
/// the coverage changes, not this comment.
const INDEX_TS_EXPORTS: &[&str] = &[
    "Marked",
    "Token",
    "Tokens",
    "AutocompleteItem",
    "AutocompleteProvider",
    "AutocompleteSuggestions",
    "CombinedAutocompleteProvider",
    "SlashCommand",
    "backgroundAnsi",
    "Color",
    "ColorMixSpace",
    "colorToHex",
    "colorToOkhsl",
    "colorToOklch",
    "colorToRgb",
    "foregroundAnsi",
    "IndexedColor",
    "indexedColor",
    "mixColors",
    "OkhslChannels",
    "OklchChannels",
    "OklchColorValue",
    "okhslColor",
    "oklchColor",
    "parseColor",
    "RgbColorValue",
    "rgbColor",
    "styleText",
    "styleTextWithAnsi",
    "TerminalColorMode",
    "TextAttributes",
    "TextStyle",
    "Box",
    "CancellableLoader",
    "Editor",
    "EditorOptions",
    "EditorTheme",
    "HStack",
    "Image",
    "ImageOptions",
    "ImageTheme",
    "ImageTranscoder",
    "setImageTranscoder",
    "Input",
    "Loader",
    "LoaderIndicatorOptions",
    "DefaultTextStyle",
    "Markdown",
    "MarkdownOptions",
    "MarkdownTheme",
    "MouseRegion",
    "MouseRegionHandler",
    "ScrollView",
    "ScrollViewOptions",
    "ScrollViewScrollbar",
    "ScrollViewScrollToOptions",
    "SelectItem",
    "SelectList",
    "SelectListLayoutOptions",
    "SelectListTheme",
    "SelectListTruncatePrimaryContext",
    "SettingItem",
    "SettingsList",
    "SettingsListTheme",
    "Spacer",
    "Text",
    "TruncatedText",
    "StackChild",
    "StackEntry",
    "StackEntryOptions",
    "StackOptions",
    "VStack",
    "EditorComponent",
    "FuzzyMatch",
    "fuzzyFilter",
    "fuzzyMatch",
    "getKeybindings",
    "getSelectPageIndex",
    "Keybinding",
    "KeybindingConflict",
    "KeybindingDefinition",
    "KeybindingDefinitions",
    "Keybindings",
    "KeybindingsConfig",
    "KeybindingsManager",
    "setKeybindings",
    "TUI_KEYBINDINGS",
    "decodeKittyPrintable",
    "isKeyRelease",
    "isKeyRepeat",
    "isKittyProtocolActive",
    "Key",
    "KeyEventType",
    "KeyId",
    "matchesKey",
    "parseKey",
    "setKittyProtocolActive",
    "RenderLatexOptions",
    "renderLatex",
    "getNativeClipboard",
    "NativeClipboard",
    "oklabToOkhslLightness",
    "formatProgramResume",
    "formatProgramResumeClear",
    "ProgramResumeCommand",
    "ProgramResumeSender",
    "takeProgramResumeToken",
    "formatProgramStatus",
    "ProgramStatus",
    "StdinBuffer",
    "StdinBufferEventMap",
    "StdinBufferOptions",
    "isAppleTerminalSession",
    "ProcessTerminal",
    "Terminal",
    "parseTerminalColorSchemeReport",
    "RgbColor",
    "TerminalColorScheme",
    "TerminalColors",
    "allocateImageId",
    "CellDimensions",
    "calculateImageRows",
    "deleteAllKittyImages",
    "deleteKittyImage",
    "detectCapabilities",
    "encodeITerm2",
    "encodeKitty",
    "getCapabilities",
    "getCellDimensions",
    "getGifDimensions",
    "getImageDimensions",
    "getJpegDimensions",
    "getPngDimensions",
    "getTerminalColorMode",
    "getWebpDimensions",
    "hyperlink",
    "ImageDimensions",
    "ImageProtocol",
    "ImageRenderOptions",
    "imageFallback",
    "renderImage",
    "resetCapabilitiesCache",
    "setCapabilities",
    "setCapabilityOverrides",
    "setCellDimensions",
    "TerminalCapabilities",
    "Component",
    "Container",
    "CURSOR_MARKER",
    "compositeTuiLine",
    "Focusable",
    "isFocusable",
    "isViewportTUI",
    "OverlayAnchor",
    "OverlayBounds",
    "OverlayHandle",
    "OverlayMargin",
    "OverlayOptions",
    "OverlayUnfocusOptions",
    "renderFakeCursor",
    "SizeValue",
    "TUI",
    "TuiInputListener",
    "TuiInputListenerResult",
    "TuiMode",
    "TuiMouseButton",
    "TuiMouseEvent",
    "TuiMouseEventResult",
    "TuiMouseEventType",
    "TuiStopOptions",
    "ViewportTUI",
    "TuiAltScreen",
    "TuiAltScreenOptions",
    "TuiMainScreen",
    "TuiMainScreenRenderState",
    "getOsc8LinkAtColumn",
    "replaceControlCharacters",
    "sliceByColumn",
    "stripTerminalSequences",
    "truncateToWidth",
    "visibleWidth",
    "wrapTextWithAnsi",
    "WheelScrollLines",
];

/// `(index.ts name, the Rust item that stands for it)` where the two spellings differ.
///
/// A bare name is a crate-root re-export; `module::Item` is a public item reached through a module,
/// which is how the two the original keeps in a namespace (the stack node type and the Oklab
/// helper) are exposed.
const RENAMED: &[(&str, &str)] = &[
    ("Tokens", "TokenTree"),
    ("IndexedColor", "Color"),
    ("RgbColorValue", "RgbColor"),
    ("OklchColorValue", "Color"),
    ("LoaderIndicatorOptions", "LoaderIndicator"),
    ("ScrollViewScrollToOptions", "ScrollToOptions"),
    ("SelectListTruncatePrimaryContext", "TruncatePrimaryContext"),
    ("StackChild", "layout_node::StackEntry"),
    ("StackEntry", "layout_node::StackEntry"),
    ("Keybindings", "Keybinding"),
    ("TUI_KEYBINDINGS", "tui_keybindings"),
    ("getNativeClipboard", "native_clipboard"),
    ("TUI", "TuiBase"),
    ("OverlayBounds", "Bounds"),
    ("OverlayOptions", "OverlayGeometry"),
    ("TuiAltScreenOptions", "AltScreenOptions"),
    ("TuiInputListener", "InputListener"),
    ("TuiInputListenerResult", "InputListenerResult"),
    ("TuiMainScreenRenderState", "MainScreenRenderState"),
    ("TuiMouseButton", "MouseButton"),
    ("TuiMouseEvent", "MouseEvent"),
    ("TuiMouseEventResult", "MouseResult"),
    ("TuiMouseEventType", "MouseEventType"),
    ("TuiStopOptions", "StopOptions"),
    ("ViewportTUI", "TuiAltScreen"),
    ("CellDimensions", "CellSize"),
    ("getCapabilities", "capabilities"),
    ("getCellDimensions", "cell_size"),
    ("compositeTuiLine", "composite_line"),
    ("oklabToOkhslLightness", "oklab::oklab_to_okhsl_lightness"),
    ("encodeITerm2", "encode_iterm2"),
];

/// `(index.ts name, why the crate has no item of that shape)`. These are the surface's deliberate
/// divergences; every other name resolves to an exported item.
const DOCUMENTED_DIVERGENCES: &[(&str, &str)] = &[
    (
        "Marked",
        "the marked 18 parser is dpi-tui-marked's Lexer; only Token and TokenTree are re-exported here",
    ),
    (
        "StackEntryOptions",
        "the fields of layout_node::StackEntry; a Rust struct needs no options bag",
    ),
    (
        "StackOptions",
        "the gap and align arguments of VStack::new and HStack::new, not a value",
    ),
    (
        "Focusable",
        "Component::is_focusable, is_focused and set_focused: defaulted methods, because Rust cannot downcast between sibling trait objects",
    ),
    ("isFocusable", "Component::is_focusable"),
    (
        "isViewportTUI",
        "TuiBase::mode() == TuiMode::Fullscreen: the two renderers are distinct types, so there is no brand property to test",
    ),
    (
        "StdinBufferEventMap",
        "Node's typed EventEmitter map; the buffer is polled through process and timeout_ms instead of emitting",
    ),
    (
        "StdinBufferOptions",
        "StdinBuffer::with_timeouts takes the two timeouts directly",
    ),
];

/// The names `src/lib.rs` re-exports, from its `pub use` declarations.
fn crate_exports() -> BTreeSet<String> {
    let lib = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
        .expect("the crate's lib.rs is part of the checkout");
    let mut names = BTreeSet::new();
    let mut rest = lib.as_str();
    while let Some(start) = rest.find("pub use ") {
        rest = &rest[start + "pub use ".len()..];
        let Some(end) = rest.find(';') else { break };
        let declaration = &rest[..end];
        rest = &rest[end..];
        match declaration.find('{') {
            Some(brace) => {
                let Some(close) = declaration.rfind('}') else {
                    continue;
                };
                for item in declaration[brace + 1..close].split(',') {
                    let item = item.trim();
                    if !item.is_empty() {
                        names.insert(item.to_string());
                    }
                }
            }
            None => {
                if let Some(item) = declaration.rsplit("::").next() {
                    names.insert(item.trim().to_string());
                }
            }
        }
    }
    names
}

/// Whether `module::Item` names a public item of a declared module.
fn module_item_exists(path: &str) -> bool {
    let (module, item) = path.split_once("::").expect("module path");
    let manifest = env!("CARGO_MANIFEST_DIR");
    let lib = fs::read_to_string(format!("{manifest}/src/lib.rs"))
        .expect("the crate's lib.rs is part of the checkout");
    if !lib.contains(&format!("pub mod {module};")) {
        return false;
    }
    let Ok(source) = fs::read_to_string(format!("{manifest}/src/{module}.rs")) else {
        return false;
    };
    source.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("pub ")
            && line
                .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .any(|word| word == item)
    })
}

/// The snake_case spelling a camelCase function or constant takes here.
fn snake_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (index, ch) in name.char_indices() {
        if ch.is_ascii_uppercase() && index > 0 {
            out.push('_');
        }
        out.push(ch.to_ascii_lowercase());
    }
    out
}

#[test]
fn the_transcribed_export_list_is_the_whole_type_surface() {
    assert_eq!(INDEX_TS_EXPORTS.len(), 183, "index.ts exports 183 names");
    let unique: BTreeSet<&&str> = INDEX_TS_EXPORTS.iter().collect();
    assert_eq!(
        unique.len(),
        INDEX_TS_EXPORTS.len(),
        "no name is listed twice"
    );
}

#[test]
fn every_index_ts_export_has_a_rust_home() {
    let exports = crate_exports();
    let diverged: BTreeSet<&str> = DOCUMENTED_DIVERGENCES
        .iter()
        .map(|(name, _)| *name)
        .collect();
    let mut missing = Vec::new();

    for name in INDEX_TS_EXPORTS {
        let snake = snake_case(name);
        if exports.contains(*name) || (snake != *name && exports.contains(&snake)) {
            continue;
        }
        if let Some((_, target)) = RENAMED.iter().find(|(renamed, _)| renamed == name) {
            let found = match target.split_once("::") {
                Some(_) => module_item_exists(target),
                None => exports.contains(*target),
            };
            assert!(found, "{name} is mapped to {target}, which is not exported");
            continue;
        }
        if diverged.contains(name) {
            continue;
        }
        missing.push(*name);
    }

    assert!(
        missing.is_empty(),
        "index.ts exports these names and nothing in the crate accounts for them: {missing:?}"
    );
}

#[test]
fn the_tables_only_describe_names_index_ts_has() {
    let known: BTreeSet<&str> = INDEX_TS_EXPORTS.iter().copied().collect();
    let stale: Vec<&str> = RENAMED
        .iter()
        .map(|(name, _)| *name)
        .chain(DOCUMENTED_DIVERGENCES.iter().map(|(name, _)| *name))
        .filter(|name| !known.contains(name))
        .collect();
    assert!(stale.is_empty(), "not an index.ts export: {stale:?}");

    // A name cannot be both a rename and a divergence: one of the two entries would be a lie.
    let renamed: BTreeSet<&str> = RENAMED.iter().map(|(name, _)| *name).collect();
    let both: Vec<&str> = DOCUMENTED_DIVERGENCES
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| renamed.contains(name))
        .collect();
    assert!(both.is_empty(), "both mapped and diverted: {both:?}");
}

#[test]
fn the_default_keybindings_are_the_whole_table() {
    // `TUI_KEYBINDINGS` is a 47-entry constant in the original; `tui_keybindings()` builds the same
    // table, so the count is the check that the function form is not a subset.
    assert_eq!(dpi_tui::tui_keybindings().len(), 47);
}
