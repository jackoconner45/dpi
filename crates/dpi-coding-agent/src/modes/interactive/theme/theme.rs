// The theme every interactive component renders through.
//
// `theme.ts` is 1,111 lines and is the single prerequisite of all 22 ported components: each of them
// imports `theme` / `getMarkdownTheme` to colour its output. What the original splits across
// `theme-tokens.ts` (the token table) and `theme-schema.ts` (the validator) is already ported; this is
// the object itself.
//
// ## What is precomputed, and why
//
// `fg()`/`bg()` sit on the render hot path - called once per coloured span, dozens of times per frame -
// so the original builds the escape sequence for every token once, in the constructor, and `fg` is then
// a lookup and a concatenation. The port does the same with a `Vec` indexed by token, which is faster
// than the original's `Map` and equally simple.
//
// ## The built-in themes are embedded
//
// The original resolves `dark.json` and `light.json` from the package directory at runtime, because a
// Bun binary and a source checkout keep them in different places. A Rust binary has no package
// directory to look in, so the two files are `include_str!`ed: the same 78-line documents, resolved at
// compile time. A theme a user writes is still read from disk, which is the part that has to be.
//
// ## What is not here
//
// `chalk` styling (`bold`, `italic`, …) is four SGR sequences and lives here rather than pulling in a
// colour crate. `system-theme.ts` (655 lines) is absent: it generates a theme from the terminal's own
// palette on macOS-style terminals, and the detection half needs `osascript`/`defaults` reads that have
// no portable counterpart. `getThemeByName` answers for the embedded pair plus any theme found on disk.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use dpi_ai_core::{JsonValue, ModelThinkingLevel};
use dpi_tui::colors::{
    Color, TerminalColorMode, background_ansi, color_to_hex, foreground_ansi, mix_colors,
    parse_color, rgb_color,
};
use dpi_tui::terminal_colors::{RgbColor, TerminalColors};

use crate::config::{PackageInfo, get_custom_themes_dir, get_themes_dir};
use crate::modes::interactive::theme::system_theme::{
    SYSTEM_THEME_NAME as SYS_NAME, SystemThemeInput, generate_system_theme_colors,
    terminal_appearance,
};
use crate::modes::interactive::theme::theme_schema::validate_theme_json;
use crate::modes::interactive::theme::theme_tokens::THEME_TOKENS;
use crate::text::strip_bom;
use crate::utils::paths::sorted_dir_entries;

pub use crate::modes::interactive::theme::system_theme::SYSTEM_THEME_NAME;

/// The two themes that ship with the package, resolved at compile time.
const DARK_JSON: &str = include_str!("../../../../assets/theme/dark.json");
const LIGHT_JSON: &str = include_str!("../../../../assets/theme/light.json");

/// A theme token's colour, as the JSON documents spell it: a CSS colour string or a 256-colour index.
#[derive(Clone, Debug, PartialEq)]
pub enum ThemeColorValue {
    /// A named, hex or `rgb()` colour.
    Text(String),
    /// A palette index, `0..=255`.
    Index(u8),
}

impl ThemeColorValue {
    /// The value as the original's `string | number`.
    #[must_use]
    pub fn as_ansi(&self, mode: TerminalColorMode, background: bool) -> String {
        let color = match self {
            ThemeColorValue::Text(text) => parse_color(text),
            ThemeColorValue::Index(index) => parse_color_index(*index),
        };
        match color {
            Ok(color) => {
                if background {
                    background_ansi(color, mode)
                } else {
                    foreground_ansi(color, mode)
                }
            }
            // An unparsable colour is a broken theme, not a crash: the token renders with no colour,
            // which is visible and harmless, and `validate` refuses the document before it gets here.
            Err(_) => String::new(),
        }
    }
}

/// `parse_color_index`, since `dpi-tui` exposes it under a different name.
fn parse_color_index(index: u8) -> Result<Color, String> {
    dpi_tui::colors::parse_color_index(f64::from(index))
}

/// How a piece of text is styled: the attributes the original's `TextAttributes` carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThemeStyle {
    /// Bold (SGR 1).
    pub bold: bool,
    /// Faint (SGR 2).
    pub dim: bool,
    /// Italic (SGR 3).
    pub italic: bool,
    /// Underline (SGR 4).
    pub underline: bool,
    /// Inverse (SGR 7).
    pub inverse: bool,
    /// Strikethrough (SGR 9).
    pub strikethrough: bool,
}

/// The background a theme is designed for, which decides a brand colour's form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeAppearance {
    /// Light text on a dark background.
    Dark,
    /// Dark text on a light background.
    Light,
}

/// Alias matching `theme.ts`'s `TerminalTheme`.
pub type TerminalTheme = ThemeAppearance;

/// A theme listed by `get_available_themes_with_paths`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeInfo {
    /// Theme name (`system`, `dark`, `light`, or custom theme name).
    pub name: String,
    /// Path to the custom or built-in theme JSON, or `None` for generated/in-memory themes.
    pub path: Option<String>,
}

/// Result returned by `set_theme` and `InteractiveThemeController::set_theme_name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeResult {
    /// Whether the requested theme loaded cleanly.
    pub success: bool,
    /// Error message when falling back to the system theme.
    pub error: Option<String>,
}

impl ThemeResult {
    /// Successful theme activation.
    #[must_use]
    pub fn ok() -> Self {
        Self {
            success: true,
            error: None,
        }
    }
}

/// Explicit export background colors from theme JSON, when specified.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThemeExportColors {
    /// `export.pageBg` CSS color.
    pub page_bg: Option<String>,
    /// `export.cardBg` CSS color.
    pub card_bg: Option<String>,
    /// `export.infoBg` CSS color.
    pub info_bg: Option<String>,
}

/// A font style a caller asks of a token.
#[derive(Clone, Debug, PartialEq)]
pub enum StyleColor {
    /// A token, looked up in the theme.
    Token(String),
    /// A literal colour, used as given.
    Literal(Color),
}

/// One theme: the escape sequence for every token, plus its non-colour attributes.
#[derive(Clone, Debug)]
pub struct Theme {
    name: Option<String>,
    source_path: Option<String>,
    mode: TerminalColorMode,
    /// The background this theme is designed for, either declared or detected from its own colours.
    appearance: Option<ThemeAppearance>,
    /// Foreground escape sequences, indexed by token position in [`THEME_TOKENS`].
    fg_ansi: Vec<Option<String>>,
    /// Background escape sequences, likewise.
    bg_ansi: Vec<Option<String>>,
    /// Concrete parsed colors indexed by token position for HTML export and system resolution.
    concrete_colors: Vec<Option<Color>>,
    /// Tokens configured as `""` (terminal default) in each slot.
    default_fg_tokens: Vec<usize>,
    default_bg_tokens: Vec<usize>,
    /// Tokens rendered faint on top of their colour.
    dim_tokens: Vec<String>,
}

/// Detects the background a theme is designed for from the lightness of its own colours.
///
/// Palette entries 0-15 follow the user's terminal theme, so they say nothing about this one and are
/// excluded; an average of what is left is compared between foregrounds and backgrounds.
fn detect_appearance(foregrounds: &[Color], backgrounds: &[Color]) -> Option<ThemeAppearance> {
    fn average_lightness(colors: &[Color]) -> Option<f64> {
        let fixed: Vec<&Color> = colors
            .iter()
            .filter(|color| !matches!(color, Color::Indexed(index) if *index < 16))
            .collect();
        if fixed.is_empty() {
            return None;
        }
        let total: f64 = fixed
            .iter()
            .map(|color| dpi_tui::colors::color_to_oklch(**color).l)
            .sum();
        Some(total / fixed.len() as f64)
    }
    let foreground = average_lightness(foregrounds);
    let background = average_lightness(backgrounds);
    match (foreground, background) {
        (Some(foreground), Some(background)) => Some(if background < foreground {
            ThemeAppearance::Dark
        } else {
            ThemeAppearance::Light
        }),
        (None, Some(background)) => Some(if background < 0.5 {
            ThemeAppearance::Dark
        } else {
            ThemeAppearance::Light
        }),
        (Some(foreground), None) => Some(if foreground > 0.5 {
            ThemeAppearance::Dark
        } else {
            ThemeAppearance::Light
        }),
        (None, None) => None,
    }
}

impl Theme {
    /// Builds a theme from a parsed document.
    ///
    /// A token the document omits renders with the terminal's default foreground or background, which
    /// is the original's `""` value: `\x1b[39m` and `\x1b[49m`.
    #[must_use]
    pub fn from_json(
        name: Option<&str>,
        source_path: Option<&str>,
        mode: TerminalColorMode,
        document: &JsonValue,
        dim: &[String],
    ) -> Self {
        let colors = document.get("colors").unwrap_or(document);
        let vars = document.get("vars");
        let mut values = BTreeMap::new();
        for (token, _) in THEME_TOKENS {
            let Some(slot) = colors.get(token) else {
                continue;
            };
            let resolved = match slot.as_str() {
                Some(alias) => resolve_var_ref(alias, vars),
                None => theme_color_value(slot),
            };
            if let Some(value) = resolved {
                values.insert((*token).to_owned(), value);
            }
        }
        let appearance = document
            .get("appearance")
            .and_then(JsonValue::as_str)
            .and_then(|appearance| match appearance {
                "dark" => Some(ThemeAppearance::Dark),
                "light" => Some(ThemeAppearance::Light),
                _ => None,
            });
        Self::from_values(name, source_path, mode, appearance, &values, dim)
    }

    /// Builds a theme from already-resolved token values and applies token fallbacks.
    #[must_use]
    pub fn from_values(
        name: Option<&str>,
        source_path: Option<&str>,
        mode: TerminalColorMode,
        declared_appearance: Option<ThemeAppearance>,
        values: &BTreeMap<String, ThemeColorValue>,
        dim: &[String],
    ) -> Self {
        let resolved_values = with_theme_token_fallbacks(values);
        let mut fg_ansi = vec![None; THEME_TOKENS.len()];
        let mut bg_ansi = vec![None; THEME_TOKENS.len()];
        let mut concrete_colors = vec![None; THEME_TOKENS.len()];
        let mut default_fg_tokens = Vec::new();
        let mut default_bg_tokens = Vec::new();
        let mut foregrounds: Vec<Color> = Vec::new();
        let mut backgrounds: Vec<Color> = Vec::new();

        for (position, (token, descriptor)) in THEME_TOKENS.iter().enumerate() {
            let is_background = descriptor.slot
                == crate::modes::interactive::theme::theme_tokens::ThemeSlot::Background;
            let Some(value) = resolved_values.get(*token) else {
                continue;
            };
            if *value == ThemeColorValue::Text(String::new()) {
                if is_background {
                    default_bg_tokens.push(position);
                    bg_ansi[position] = Some("\x1b[49m".to_owned());
                } else {
                    default_fg_tokens.push(position);
                    fg_ansi[position] = Some("\x1b[39m".to_owned());
                }
                continue;
            }
            let resolved = match value {
                ThemeColorValue::Text(text) => parse_color(text),
                ThemeColorValue::Index(index) => parse_color_index(*index),
            };
            if let Ok(color) = resolved {
                concrete_colors[position] = Some(color);
                if is_background {
                    backgrounds.push(color);
                } else {
                    foregrounds.push(color);
                }
            }
            let ansi = value.as_ansi(mode, is_background);
            if is_background {
                bg_ansi[position] = Some(ansi);
            } else {
                fg_ansi[position] = Some(ansi);
            }
        }

        let appearance =
            declared_appearance.or_else(|| detect_appearance(&foregrounds, &backgrounds));

        Self {
            name: name.map(str::to_owned),
            source_path: source_path.map(str::to_owned),
            mode,
            appearance,
            fg_ansi,
            bg_ansi,
            concrete_colors,
            default_fg_tokens,
            default_bg_tokens,
            dim_tokens: dim.to_vec(),
        }
    }

    /// The background this theme is designed for.
    ///
    /// `None` when the theme neither declares one nor has fixed colours to detect it from - a theme made
    /// only of palette indices says nothing, because those follow the user's terminal.
    #[must_use]
    pub fn appearance(&self) -> Option<ThemeAppearance> {
        self.appearance
    }

    /// The theme's name, when it has one.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// The file it was loaded from, when it came from one.
    #[must_use]
    pub fn source_path(&self) -> Option<&str> {
        self.source_path.as_deref()
    }

    /// The colour mode every escape sequence was built for.
    #[must_use]
    pub fn color_mode(&self) -> TerminalColorMode {
        self.mode
    }

    /// The escape sequence for a foreground token, which is `fg` minus the text.
    #[must_use]
    pub fn fg_ansi(&self, token: &str) -> Option<&str> {
        let position = token_position(token)?;
        self.fg_ansi.get(position)?.as_deref()
    }

    /// The escape sequence for a background token.
    #[must_use]
    pub fn bg_ansi(&self, token: &str) -> Option<&str> {
        let position = token_position(token)?;
        self.bg_ansi.get(position)?.as_deref()
    }

    /// Colours `text` with a foreground token, restoring the default afterwards.
    ///
    /// An unknown token yields the text uncoloured rather than a panic: a component asking for a token
    /// its theme lacks is a theme bug, and a broken frame is a better answer than a dead process.
    #[must_use]
    pub fn fg(&self, token: &str, text: &str) -> String {
        let Some(ansi) = self.fg_ansi(token) else {
            return text.to_owned();
        };
        if self.dim_tokens.iter().any(|dim| dim == token) {
            return format!("{ansi}\x1b[2m{text}\x1b[22;39m");
        }
        format!("{ansi}{text}\x1b[39m")
    }

    /// Colours `text` with a background token, restoring the default afterwards.
    #[must_use]
    pub fn bg(&self, token: &str, text: &str) -> String {
        let Some(ansi) = self.bg_ansi(token) else {
            return text.to_owned();
        };
        format!("{ansi}{text}\x1b[49m")
    }

    /// Applies a style, resolving token names through this theme.
    #[must_use]
    pub fn style(
        &self,
        text: &str,
        fg: Option<&StyleColor>,
        bg: Option<&StyleColor>,
        style: ThemeStyle,
    ) -> String {
        let mut dim = style.dim;
        let fg_ansi = fg.map(|color| match color {
            StyleColor::Token(token) => {
                // The original folds a token's dim flag into the style, so a call site need not know.
                if self.dim_tokens.iter().any(|dim_token| dim_token == token) {
                    dim = true;
                }
                self.fg_ansi(token).unwrap_or_default().to_owned()
            }
            StyleColor::Literal(color) => foreground_ansi(*color, self.mode),
        });
        let bg_ansi = bg.map(|color| match color {
            StyleColor::Token(token) => self.bg_ansi(token).unwrap_or_default().to_owned(),
            StyleColor::Literal(color) => background_ansi(*color, self.mode),
        });
        style_text(
            text,
            fg_ansi.as_deref(),
            bg_ansi.as_deref(),
            ThemeStyle { dim, ..style },
        )
    }

    /// Bold, as `chalk.bold`.
    #[must_use]
    pub fn bold(&self, text: &str) -> String {
        format!("\x1b[1m{text}\x1b[22m")
    }

    /// Italic, as `chalk.italic`.
    #[must_use]
    pub fn italic(&self, text: &str) -> String {
        format!("\x1b[3m{text}\x1b[23m")
    }

    /// Underline, as `chalk.underline`.
    #[must_use]
    pub fn underline(&self, text: &str) -> String {
        format!("\x1b[4m{text}\x1b[24m")
    }

    /// Inverse video, as `chalk.inverse`.
    #[must_use]
    pub fn inverse(&self, text: &str) -> String {
        format!("\x1b[7m{text}\x1b[27m")
    }

    /// Strikethrough, as `chalk.strikethrough`.
    #[must_use]
    pub fn strikethrough(&self, text: &str) -> String {
        format!("\x1b[9m{text}\x1b[29m")
    }

    /// Opening ANSI sequence for a foreground token, including faint SGR 2 when dimmed.
    #[must_use]
    pub fn get_fg_ansi(&self, token: &str) -> String {
        let Some(ansi) = self.fg_ansi(token) else {
            return String::new();
        };
        if self.dim_tokens.iter().any(|dim| dim == token) {
            format!("{ansi}\x1b[2m")
        } else {
            ansi.to_owned()
        }
    }

    /// Opening ANSI sequence for a background token.
    #[must_use]
    pub fn get_bg_ansi(&self, token: &str) -> String {
        self.bg_ansi(token).unwrap_or_default().to_owned()
    }

    /// Thinking level token name for a thinking border.
    #[must_use]
    pub fn thinking_border_token(level: ModelThinkingLevel) -> &'static str {
        match level {
            ModelThinkingLevel::Off => "thinkingOff",
            ModelThinkingLevel::Minimal => "thinkingMinimal",
            ModelThinkingLevel::Low => "thinkingLow",
            ModelThinkingLevel::Medium => "thinkingMedium",
            ModelThinkingLevel::High => "thinkingHigh",
            ModelThinkingLevel::Xhigh => "thinkingXhigh",
            ModelThinkingLevel::Max => "thinkingMax",
        }
    }

    /// Paints a thinking border string in the token for `level`.
    #[must_use]
    pub fn get_thinking_border_color(&self, level: ModelThinkingLevel, text: &str) -> String {
        self.fg(Self::thinking_border_token(level), text)
    }

    /// Paints a bash-mode border string.
    #[must_use]
    pub fn get_bash_mode_border_color(&self, text: &str) -> String {
        self.fg("bashMode", text)
    }

    /// Concrete color map for all tokens (filling terminal defaults and mixing faint tokens).
    #[must_use]
    pub fn colors(&self, terminal: &TerminalColors) -> BTreeMap<String, Color> {
        let appearance = self.appearance.unwrap_or_else(get_terminal_theme);
        let (guess_fg, guess_bg) = match appearance {
            ThemeAppearance::Dark => (
                parse_color("#e5e5e7").expect("hex constant"),
                parse_color("#000000").expect("hex constant"),
            ),
            ThemeAppearance::Light => (
                parse_color("#000000").expect("hex constant"),
                parse_color("#ffffff").expect("hex constant"),
            ),
        };
        let to_color = |rgb: Option<RgbColor>, fallback: Color| -> Color {
            rgb.and_then(|c| rgb_color(c.r, c.g, c.b).ok())
                .unwrap_or(fallback)
        };
        let foreground = to_color(terminal.foreground, guess_fg);
        let background = to_color(terminal.background, guess_bg);

        let mut map = BTreeMap::new();
        for (pos, (token, _)) in THEME_TOKENS.iter().enumerate() {
            if let Some(color) = self.concrete_colors[pos] {
                map.insert((*token).to_owned(), color);
            }
        }
        for &pos in &self.default_fg_tokens {
            map.insert(THEME_TOKENS[pos].0.to_owned(), foreground);
        }
        for &pos in &self.default_bg_tokens {
            map.insert(THEME_TOKENS[pos].0.to_owned(), background);
        }
        for token in &self.dim_tokens {
            if let Some(color) = map.get(token).copied()
                && let Ok(mixed) = mix_colors(
                    color,
                    background,
                    0.4,
                    dpi_tui::colors::ColorMixSpace::Oklch,
                )
            {
                map.insert(token.clone(), mixed);
            }
        }
        map
    }
}

/// Wraps `text` in the given sequences, opening them in a fixed order and closing in reverse.
fn style_text(text: &str, fg: Option<&str>, bg: Option<&str>, style: ThemeStyle) -> String {
    let mut open = String::new();
    let mut close = String::new();
    if style.bold {
        open.push_str("\x1b[1m");
        close.insert_str(0, "\x1b[22m");
    }
    if style.dim {
        open.push_str("\x1b[2m");
        close.insert_str(0, "\x1b[22m");
    }
    if style.italic {
        open.push_str("\x1b[3m");
        close.insert_str(0, "\x1b[23m");
    }
    if style.underline {
        open.push_str("\x1b[4m");
        close.insert_str(0, "\x1b[24m");
    }
    if style.inverse {
        open.push_str("\x1b[7m");
        close.insert_str(0, "\x1b[27m");
    }
    if style.strikethrough {
        open.push_str("\x1b[9m");
        close.insert_str(0, "\x1b[29m");
    }
    let fg = fg.unwrap_or("");
    let bg = bg.unwrap_or("");
    let fg_close = if fg.is_empty() { "" } else { "\x1b[39m" };
    let bg_close = if bg.is_empty() { "" } else { "\x1b[49m" };
    format!("{fg}{bg}{open}{text}{close}{bg_close}{fg_close}")
}

/// Reads one token's value from a document, accepting the two spellings the schema allows.
fn theme_color_value(value: &JsonValue) -> Option<ThemeColorValue> {
    if let Some(text) = value.as_str() {
        return Some(ThemeColorValue::Text(text.to_owned()));
    }
    let index = value.as_number()?.get();
    if index.fract() == 0.0 && (0.0..=255.0).contains(&index) {
        return Some(ThemeColorValue::Index(index as u8));
    }
    None
}

/// A token's position in [`THEME_TOKENS`], which is what the ANSI vectors are indexed by.
fn token_position(token: &str) -> Option<usize> {
    THEME_TOKENS.iter().position(|(name, _)| *name == token)
}

fn resolve_var_ref(alias: &str, vars: Option<&JsonValue>) -> Option<ThemeColorValue> {
    let mut visited = BTreeSet::new();
    let mut current = alias;
    loop {
        if current.is_empty()
            || current.starts_with('#')
            || current.to_ascii_lowercase().starts_with("oklch(")
            || current.to_ascii_lowercase().starts_with("okhsl(")
        {
            return Some(ThemeColorValue::Text(current.to_owned()));
        }
        if !visited.insert(current.to_owned()) {
            return None;
        }
        let target = vars.and_then(|map| map.get(current))?;
        if let Some(next) = target.as_str() {
            current = next;
        } else {
            return theme_color_value(target);
        }
    }
}

fn with_theme_token_fallbacks(
    values: &BTreeMap<String, ThemeColorValue>,
) -> BTreeMap<String, ThemeColorValue> {
    let mut resolved = values.clone();
    for (name, descriptor) in THEME_TOKENS {
        let Some(fallback) = descriptor.fallback else {
            continue;
        };
        if resolved.contains_key(*name) {
            continue;
        }
        if let Some(fallback_value) = resolved.get(fallback).cloned() {
            resolved.insert((*name).to_owned(), fallback_value);
        }
    }
    resolved
}

/// The embedded themes, parsed once.
fn builtin_documents() -> &'static BTreeMap<&'static str, JsonValue> {
    static BUILTIN: OnceLock<BTreeMap<&'static str, JsonValue>> = OnceLock::new();
    BUILTIN.get_or_init(|| {
        let mut documents = BTreeMap::new();
        for (name, text) in [("dark", DARK_JSON), ("light", LIGHT_JSON)] {
            let parsed: JsonValue =
                serde_json::from_str(text).expect("the embedded theme document is valid JSON");
            documents.insert(name, parsed);
        }
        documents
    })
}

/// The names of the themes that ship, weakest first: `dark`, then `light`.
#[must_use]
pub fn available_themes() -> Vec<&'static str> {
    builtin_documents().keys().copied().collect()
}

/// A theme by name, from the embedded pair or a document the caller supplies.
///
/// The original also scans a themes directory; that needs a config directory this crate resolves at
/// the host's discretion, so a user theme arrives as a parsed document instead.
#[must_use]
pub fn theme_by_name(name: &str, mode: TerminalColorMode) -> Option<Theme> {
    let document = builtin_documents().get(name)?;
    Some(Theme::from_json(Some(name), None, mode, document, &[]))
}

/// The `SelectList` theme, which every selector needs.
///
/// Five painters over five tokens: the selection in `accent`, everything secondary in `muted`. Built per
/// call rather than cached because it is five `Rc`s, and a selector captures it at construction anyway.
#[must_use]
pub fn select_list_theme(
    theme: &'static Theme,
) -> dpi_tui::components::select_list::SelectListTheme {
    use dpi_tui::components::select_list::SelectListTheme;
    use dpi_tui::components::style::Painter;
    let accent: Painter = std::rc::Rc::new(move |text: &str| theme.fg("accent", text));
    let muted: Painter = std::rc::Rc::new(move |text: &str| theme.fg("muted", text));
    SelectListTheme {
        selected_prefix: accent.clone(),
        selected_text: accent,
        description: muted.clone(),
        scroll_info: muted.clone(),
        no_match: muted,
    }
}

/// The markdown theme, which every component that renders markdown needs.
///
/// The original's `getMarkdownTheme()` maps each `MarkdownTheme` member to one theme token, so a theme
/// change recolours markdown with no other change. Building it is cheap - fourteen closures - and the
/// result is captured per component, which is why it is a function rather than a constant: a component
/// built under one theme must not silently switch to another.
#[must_use]
pub fn markdown_theme(theme: &'static Theme) -> dpi_tui::components::markdown::MarkdownTheme {
    fn token(theme: &'static Theme, name: &'static str) -> dpi_tui::components::basic::Styler {
        std::rc::Rc::new(move |text: &str| theme.fg(name, text))
    }
    fn token_with(
        theme: &'static Theme,
        name: &'static str,
        attribute: fn(&Theme, &str) -> String,
    ) -> dpi_tui::components::basic::Styler {
        std::rc::Rc::new(move |text: &str| attribute(theme, &theme.fg(name, text)))
    }
    use dpi_tui::components::markdown::MarkdownTheme as Mt;
    Mt {
        heading: token_with(theme, "mdHeading", Theme::bold),
        link: token_with(theme, "mdLink", Theme::underline),
        link_url: token(theme, "mdLinkUrl"),
        code: token(theme, "mdCode"),
        code_block: token(theme, "mdCodeBlock"),
        code_block_border: token(theme, "mdCodeBlockBorder"),
        quote: token(theme, "mdQuote"),
        quote_border: token(theme, "mdQuoteBorder"),
        hr: token(theme, "mdHr"),
        list_bullet: token(theme, "mdListBullet"),
        bold: token_with(theme, "text", Theme::bold),
        italic: token_with(theme, "text", Theme::italic),
        strikethrough: token_with(theme, "text", Theme::strikethrough),
        underline: token_with(theme, "text", Theme::underline),
        highlight_code: Some(markdown_highlighter(
            crate::utils::syntax_highlight::ThemeRef::Static(theme),
        )),
        code_block_indent: Some("  ".to_owned()),
    }
}

/// `highlightCode` for a markdown code block: the theme's own highlighter.
///
/// `MarkdownTheme.highlight_code` is called once per code block per render, so it is the same
/// function `core::tools::renderers::index` uses for a tool row: `supportsLanguage` decides whether
/// the original would highlight at all, the language's grammar runs in the embedded highlight.js, and
/// the resulting spans are coloured with this theme's formatters. A theme is captured by `Arc` (a
/// pointer clone), so a later theme change is a different `MarkdownTheme`, not a stale one.
#[must_use]
pub fn markdown_highlighter(
    theme: crate::utils::syntax_highlight::ThemeRef,
) -> dpi_tui::components::markdown::CodeHighlighter {
    let colours = theme.clone();
    std::rc::Rc::new(move |code: &str, language: Option<&str>| -> Vec<String> {
        let plain = || -> Vec<String> {
            code.split('\n')
                .map(|line| colours.fg("mdCodeBlock", line))
                .collect()
        };
        let Some(language) =
            language.filter(|name| crate::utils::highlight_engine::supports_language(name))
        else {
            return plain();
        };
        let Some(html) = crate::utils::highlight_engine::highlight_html(code, language) else {
            return plain();
        };
        let formatters = crate::utils::syntax_highlight::theme_formatters(theme.clone());
        crate::utils::syntax_highlight::render_html(&html, &formatters)
            .split('\n')
            .map(str::to_owned)
            .collect()
    })
}

/// The theme a component renders with when the caller has no preference: `dark`, in truecolour.
#[must_use]
pub fn default_theme() -> &'static Theme {
    static DEFAULT: OnceLock<Theme> = OnceLock::new();
    DEFAULT.get_or_init(|| {
        theme_by_name("dark", TerminalColorMode::Truecolor)
            .expect("the dark theme ships with the crate")
    })
}

/// `EditorTheme` for `Arc<Theme>`.
#[must_use]
pub fn editor_theme_arc(theme: Arc<Theme>) -> dpi_tui::components::editor::EditorTheme {
    let border_theme = Arc::clone(&theme);
    dpi_tui::components::editor::EditorTheme {
        border_color: std::rc::Rc::new(move |text: &str| border_theme.fg("borderMuted", text)),
        select_list: select_list_theme_arc(theme),
    }
}

/// `SelectListTheme` for `Arc<Theme>`.
#[must_use]
pub fn select_list_theme_arc(
    theme: Arc<Theme>,
) -> dpi_tui::components::select_list::SelectListTheme {
    use dpi_tui::components::select_list::SelectListTheme;
    use dpi_tui::components::style::Painter;
    let accent_theme = Arc::clone(&theme);
    let accent: Painter = std::rc::Rc::new(move |text: &str| accent_theme.fg("accent", text));
    let muted: Painter = std::rc::Rc::new(move |text: &str| theme.fg("muted", text));
    SelectListTheme {
        selected_prefix: accent.clone(),
        selected_text: accent,
        description: muted.clone(),
        scroll_info: muted.clone(),
        no_match: muted,
    }
}

/// `MarkdownTheme` for `Arc<Theme>`.
#[must_use]
pub fn markdown_theme_arc(theme: Arc<Theme>) -> dpi_tui::components::markdown::MarkdownTheme {
    use dpi_tui::components::markdown::MarkdownTheme as Mt;
    let token = |name: &'static str| -> dpi_tui::components::basic::Styler {
        let t = Arc::clone(&theme);
        std::rc::Rc::new(move |text: &str| t.fg(name, text))
    };
    let token_with = |name: &'static str,
                      attribute: fn(&Theme, &str) -> String|
     -> dpi_tui::components::basic::Styler {
        let t = Arc::clone(&theme);
        std::rc::Rc::new(move |text: &str| attribute(&t, &t.fg(name, text)))
    };
    Mt {
        heading: token_with("mdHeading", Theme::bold),
        link: token_with("mdLink", Theme::underline),
        link_url: token("mdLinkUrl"),
        code: token("mdCode"),
        code_block: token("mdCodeBlock"),
        code_block_border: token("mdCodeBlockBorder"),
        quote: token("mdQuote"),
        quote_border: token("mdQuoteBorder"),
        hr: token("mdHr"),
        list_bullet: token("mdListBullet"),
        bold: token_with("text", Theme::bold),
        italic: token_with("text", Theme::italic),
        strikethrough: token_with("text", Theme::strikethrough),
        underline: token_with("text", Theme::underline),
        highlight_code: Some(markdown_highlighter(
            crate::utils::syntax_highlight::ThemeRef::Arc(Arc::clone(&theme)),
        )),
        code_block_indent: Some("  ".to_owned()),
    }
}

/// `SettingsListTheme` for `Arc<Theme>`.
#[must_use]
pub fn settings_list_theme_arc(
    theme: Arc<Theme>,
) -> dpi_tui::components::settings_list::SettingsListTheme {
    use dpi_tui::components::settings_list::SettingsListTheme;
    let label_t = Arc::clone(&theme);
    let value_t = Arc::clone(&theme);
    let desc_t = Arc::clone(&theme);
    let hint_t = Arc::clone(&theme);
    SettingsListTheme {
        label: std::rc::Rc::new(move |text: &str, selected: bool| {
            if selected {
                label_t.fg("accent", text)
            } else {
                text.to_owned()
            }
        }),
        value: std::rc::Rc::new(move |text: &str, selected: bool| {
            if selected {
                value_t.fg("accent", text)
            } else {
                value_t.fg("muted", text)
            }
        }),
        description: std::rc::Rc::new(move |text: &str| desc_t.fg("dim", text)),
        cursor: theme.fg("accent", "→ "),
        hint: std::rc::Rc::new(move |text: &str| hint_t.fg("dim", text)),
    }
}

#[derive(Default)]
struct ThemeRuntimeState {
    terminal_colors: TerminalColors,
    terminal_colors_pending: bool,
    terminal_color_scheme: Option<TerminalTheme>,
    current_theme_name: Option<String>,
    active_theme: Option<Arc<Theme>>,
    registered_themes: BTreeMap<String, Theme>,
    on_theme_change: Option<Arc<dyn Fn() + Send + Sync>>,
}

fn runtime_state() -> &'static Mutex<ThemeRuntimeState> {
    static STATE: OnceLock<Mutex<ThemeRuntimeState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(ThemeRuntimeState::default()))
}

/// Record the terminal's reported colors and end the pending grayscale state.
pub fn set_terminal_colors(colors: TerminalColors) {
    let mut state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
    state.terminal_colors = colors;
    state.terminal_colors_pending = false;
}

/// Snapshot the terminal's last reported colors.
#[must_use]
pub fn terminal_colors() -> TerminalColors {
    runtime_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .terminal_colors
        .clone()
}

/// Record the terminal's light/dark report (`OSC 2031` / mode 997).
pub fn set_terminal_color_scheme(scheme: Option<TerminalTheme>) {
    let mut state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
    state.terminal_color_scheme = scheme;
}

/// Render the system theme in grayscale until `set_terminal_colors` reports colors.
pub fn mark_terminal_colors_pending() {
    let mut state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
    state.terminal_colors_pending = true;
}

/// Parse an `auto` light/dark pair `"light/dark"`.
#[must_use]
pub fn parse_auto_theme_setting(theme_setting: Option<&str>) -> Option<(String, String)> {
    let setting = theme_setting?;
    let slash_index = setting.find('/')?;
    if setting[slash_index + 1..].contains('/') {
        return None;
    }
    let light_theme = setting[..slash_index].trim();
    let dark_theme = setting[slash_index + 1..].trim();
    if light_theme.is_empty() || dark_theme.is_empty() {
        return None;
    }
    Some((light_theme.to_owned(), dark_theme.to_owned()))
}

/// Resolve a theme setting (`name` or `"light/dark"`) for `terminal_theme`.
#[must_use]
pub fn resolve_theme_setting(
    theme_setting: Option<&str>,
    terminal_theme: TerminalTheme,
) -> Option<String> {
    if let Some((light_theme, dark_theme)) = parse_auto_theme_setting(theme_setting) {
        return Some(if terminal_theme == TerminalTheme::Light {
            light_theme
        } else {
            dark_theme
        });
    }
    let setting = theme_setting?;
    if setting.contains('/') {
        return None;
    }
    Some(setting.to_owned())
}

/// Classify dark/light from `COLORFGBG` (`fg;bg` or `fg;xpm;bg`).
#[must_use]
pub fn detect_color_fg_bg_theme(colorfgbg: Option<&str>) -> Option<TerminalTheme> {
    let bg = colorfgbg?.rsplit(';').next()?.trim();
    if bg.is_empty() || bg.len() > 2 || !bg.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let index: u8 = bg.parse().ok()?;
    if index > 15 {
        return None;
    }
    Some(if index <= 6 || index == 8 {
        TerminalTheme::Dark
    } else {
        TerminalTheme::Light
    })
}

/// Determine whether a terminal is dark or light from reported colors, scheme, or `COLORFGBG`.
#[must_use]
pub fn detect_terminal_theme(
    colors: &TerminalColors,
    reported_scheme: Option<TerminalTheme>,
    colorfgbg: Option<&str>,
) -> TerminalTheme {
    if let Some(background) = colors.background {
        return terminal_appearance(background, colors.foreground);
    }
    reported_scheme
        .or_else(|| detect_color_fg_bg_theme(colorfgbg))
        .unwrap_or(TerminalTheme::Dark)
}

/// Whether the terminal is currently dark or light from everything reported so far.
#[must_use]
pub fn get_terminal_theme() -> TerminalTheme {
    let (colors, scheme) = {
        let state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
        (state.terminal_colors.clone(), state.terminal_color_scheme)
    };
    let colorfgbg = std::env::var("COLORFGBG").ok();
    detect_terminal_theme(&colors, scheme, colorfgbg.as_deref())
}

fn create_system_theme(mode: TerminalColorMode) -> Theme {
    let (colors, pending, hint) = {
        let state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
        let hint = detect_terminal_theme(
            &state.terminal_colors,
            state.terminal_color_scheme,
            std::env::var("COLORFGBG").ok().as_deref(),
        );
        (
            state.terminal_colors.clone(),
            state.terminal_colors_pending,
            hint,
        )
    };
    let generated = generate_system_theme_colors(&SystemThemeInput {
        foreground: colors.foreground,
        background: colors.background,
        palette: colors.palette.as_deref(),
        saturation: Some(if pending { 0.0 } else { 1.0 }),
        appearance_hint: Some(hint),
    });
    Theme::from_values(
        Some(SYS_NAME),
        None,
        mode,
        generated.appearance,
        &generated.colors,
        &generated.dim,
    )
}

fn custom_themes_dir() -> String {
    get_custom_themes_dir(&PackageInfo::defaults())
}

/// `parseThemeJsonContent`: parse, then hold the document to the schema.
///
/// The shape check comes first, which is the order the original's `parseThemeJson` uses when no
/// validator is installed: anything that is not an object *with* a `colors` member is reported as
/// `expected an object with a "colors" map`, not as a schema pointer. A document of the right shape
/// is then held to the schema, so a colour of the wrong type still reports its pointer.
fn parse_theme_json_content(label: &str, content: &str) -> Result<JsonValue, String> {
    let parsed: JsonValue = serde_json::from_str(strip_bom(content))
        .map_err(|err| format!("Failed to parse theme {label}: {err}"))?;
    let has_colors = parsed
        .as_object()
        .is_some_and(|object| object.get("colors").is_some());
    if !has_colors {
        return Err(format!(
            "Invalid theme \"{label}\": expected an object with a \"colors\" map."
        ));
    }
    validate_theme_json(label, &parsed).map_err(|error| error.message().to_owned())?;
    Ok(parsed)
}

/// Load a theme JSON file from disk.
pub fn load_theme_from_path(
    theme_path: &str,
    mode: Option<TerminalColorMode>,
) -> Result<Theme, String> {
    let content = std::fs::read_to_string(theme_path)
        .map_err(|err| format!("Failed to read theme {theme_path}: {err}"))?;
    let document = parse_theme_json_content(theme_path, &content)?;
    let name = document.get("name").and_then(JsonValue::as_str);
    Ok(Theme::from_json(
        name,
        Some(theme_path),
        mode.unwrap_or(TerminalColorMode::Truecolor),
        &document,
        &[],
    ))
}

fn load_theme_result(name: &str, mode: Option<TerminalColorMode>) -> Result<Theme, String> {
    let color_mode = mode.unwrap_or(TerminalColorMode::Truecolor);
    if name == SYS_NAME {
        return Ok(create_system_theme(color_mode));
    }
    {
        let state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(registered) = state.registered_themes.get(name) {
            return Ok(registered.clone());
        }
    }
    if let Some(builtin) = theme_by_name(name, color_mode) {
        return Ok(builtin);
    }
    let dir = custom_themes_dir();
    let path = Path::new(&dir).join(format!("{name}.json"));
    if !path.exists() {
        return Err(format!("Theme not found: {name}"));
    }
    let path_str = path.to_string_lossy().into_owned();
    load_theme_from_path(&path_str, Some(color_mode))
}

/// Load a theme by name (`system`, `dark`, `light`, registered, or custom dir).
#[must_use]
pub fn get_theme_by_name(name: &str) -> Option<Theme> {
    load_theme_result(name, None).ok()
}

/// Replace the in-memory extension-registered themes.
pub fn set_registered_themes(themes: Vec<Theme>) -> Result<(), String> {
    for t in &themes {
        if let Some(name) = t.name()
            && name.contains('/')
        {
            return Err(format!(
                "Invalid theme name \"{name}\": theme names cannot contain \"/\" because it is reserved for automatic light/dark theme settings."
            ));
        }
    }
    let mut state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
    state.registered_themes.clear();
    for t in themes {
        if let Some(name) = t.name() {
            state.registered_themes.insert(name.to_owned(), t);
        }
    }
    Ok(())
}

/// Available theme names (`system` first, then alphabetically).
#[must_use]
pub fn get_available_themes() -> Vec<String> {
    get_available_themes_with_paths()
        .into_iter()
        .map(|info| info.name)
        .collect()
}

/// Available themes along with their JSON file paths (or `None` for generated/in-memory).
#[must_use]
pub fn get_available_themes_with_paths() -> Vec<ThemeInfo> {
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |name: String, path: Option<String>| {
        if seen.insert(name.clone()) {
            result.push(ThemeInfo { name, path });
        }
    };

    add(SYS_NAME.to_owned(), None);
    let themes_dir = get_themes_dir("");
    for name in available_themes() {
        let p = if themes_dir.is_empty() {
            None
        } else {
            Some(
                Path::new(&themes_dir)
                    .join(format!("{name}.json"))
                    .to_string_lossy()
                    .into_owned(),
            )
        };
        add(name.to_owned(), p);
    }

    let custom_dir = custom_themes_dir();
    // A custom theme's file order is `readdirSync`'s, and it decides which file wins when two declare
    // the same theme name.
    for info in custom_theme_infos(Path::new(&custom_dir)) {
        add(info.name, info.path);
    }

    let registered: Vec<(String, Option<String>)> = {
        let state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
        state
            .registered_themes
            .iter()
            .map(|(name, theme)| (name.clone(), theme.source_path().map(str::to_owned)))
            .collect()
    };
    for (name, path) in registered {
        add(name, path);
    }

    result.sort_by(|a, b| {
        if a.name == SYS_NAME {
            std::cmp::Ordering::Less
        } else if b.name == SYS_NAME {
            std::cmp::Ordering::Greater
        } else {
            a.name.cmp(&b.name)
        }
    });
    result
}

/// `getCustomThemeInfos`: the custom themes directly in `dir`, in `readdirSync` order.
///
/// A file that is not a readable theme is ignored here; the resource loader reports it during startup.
fn custom_theme_infos(dir: &Path) -> Vec<ThemeInfo> {
    let mut result = Vec::new();
    let Ok(entries) = sorted_dir_entries(dir) else {
        return result;
    };
    for (file, _) in entries {
        if !file.ends_with(".json") {
            continue;
        }
        let path = dir.join(&file);
        let path_str = path.to_string_lossy().into_owned();
        if let Ok(theme) = load_theme_from_path(&path_str, None)
            && let Some(name) = theme.name()
        {
            result.push(ThemeInfo {
                name: name.to_owned(),
                path: Some(path_str),
            });
        }
    }
    result
}

/// Initialize the active theme, falling back silently to `system` on error.
pub fn init_theme(theme_name: Option<&str>, _enable_watcher: bool) {
    let name = theme_name.unwrap_or(SYS_NAME);
    let loaded = match load_theme_result(name, None) {
        Ok(t) => (name.to_owned(), t),
        Err(_) => (
            SYS_NAME.to_owned(),
            load_theme_result(SYS_NAME, None).unwrap_or_else(|_| default_theme().clone()),
        ),
    };
    let mut state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
    state.current_theme_name = Some(loaded.0);
    state.active_theme = Some(Arc::new(loaded.1));
}

/// Set the active theme by name, falling back to `system` on failure and invoking the change hook.
pub fn set_theme(name: &str, _enable_watcher: bool) -> ThemeResult {
    let cb = {
        match load_theme_result(name, None) {
            Ok(loaded) => {
                let mut state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
                state.current_theme_name = Some(name.to_owned());
                state.active_theme = Some(Arc::new(loaded));
                state.on_theme_change.clone()
            }
            Err(error) => {
                let fallback =
                    load_theme_result(SYS_NAME, None).unwrap_or_else(|_| default_theme().clone());
                let mut state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
                state.current_theme_name = Some(SYS_NAME.to_owned());
                state.active_theme = Some(Arc::new(fallback));
                return ThemeResult {
                    success: false,
                    error: Some(error),
                };
            }
        }
    };
    if let Some(cb) = cb {
        cb();
    }
    ThemeResult::ok()
}

/// Set an explicit in-memory active theme instance.
pub fn set_theme_instance(theme_instance: Theme) {
    let cb = {
        let mut state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
        state.current_theme_name = Some("<in-memory>".to_owned());
        state.active_theme = Some(Arc::new(theme_instance));
        state.on_theme_change.clone()
    };
    if let Some(cb) = cb {
        cb();
    }
}

/// Register a callback invoked whenever the active theme changes.
pub fn on_theme_change(callback: Option<Arc<dyn Fn() + Send + Sync>>) {
    let mut state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
    state.on_theme_change = callback;
}

/// Currently active theme (initializes `system` or falls back to `default_theme` if unset).
#[must_use]
pub fn current_theme() -> Arc<Theme> {
    let state = runtime_state().lock().unwrap_or_else(|e| e.into_inner());
    state
        .active_theme
        .clone()
        .unwrap_or_else(|| Arc::new(default_theme().clone()))
}

/// Active theme name if initialized.
#[must_use]
pub fn current_theme_name() -> Option<String> {
    runtime_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .current_theme_name
        .clone()
}

/// The order the system theme's colours are declared in, which is the order `--export` writes them.
///
/// `system-theme.ts` declares its palette as one object literal, and the original's `:root` block follows
/// that literal's key order - not the token table's, and not sorted. The list below is that key order, as
/// the original's own export prints it, and it is what makes an exported document byte-identical instead
/// of merely equivalent. A JSON theme is still written in name order: its colours come from the file, and
/// the port does not keep file order.
pub const SYSTEM_EXPORT_ORDER: [&str; 56] = [
    "accent",
    "borderAccent",
    "customMessageLabel",
    "mdCode",
    "mdListBullet",
    "syntaxType",
    "border",
    "mdLink",
    "syntaxKeyword",
    "syntaxVariable",
    "success",
    "mdCodeBlock",
    "toolDiffAdded",
    "bashMode",
    "syntaxNumber",
    "error",
    "toolDiffRemoved",
    "warning",
    "mdHeading",
    "syntaxFunction",
    "syntaxString",
    "thinkingMinimal",
    "thinkingLow",
    "thinkingMedium",
    "thinkingHigh",
    "thinkingXhigh",
    "thinkingMax",
    "text",
    "userMessageText",
    "customMessageText",
    "toolTitle",
    "syntaxOperator",
    "syntaxPunctuation",
    "muted",
    "dim",
    "thinkingText",
    "toolOutput",
    "mdLinkUrl",
    "mdQuote",
    "mdQuoteBorder",
    "mdHr",
    "mdCodeBlockBorder",
    "toolDiffContext",
    "syntaxComment",
    "scrollbarTrack",
    "scrollbarThumb",
    "searchMatchText",
    "borderMuted",
    "thinkingOff",
    "selectedBg",
    "searchMatchBg",
    "userMessageBg",
    "customMessageBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];

/// The resolved colours in the order `--export` writes them: [`SYSTEM_EXPORT_ORDER`], with any token the
/// list does not name (none today) appended in name order so nothing can silently go missing.
#[must_use]
pub fn get_resolved_theme_colors_in_order(theme_name: Option<&str>) -> Vec<(String, String)> {
    let colors = get_resolved_theme_colors(theme_name);
    let mut ordered: Vec<(String, String)> = SYSTEM_EXPORT_ORDER
        .iter()
        .filter_map(|token| {
            colors
                .get(*token)
                .map(|value| ((*token).to_owned(), value.clone()))
        })
        .collect();
    for (token, value) in &colors {
        if !SYSTEM_EXPORT_ORDER.contains(&token.as_str()) {
            ordered.push((token.clone(), value.clone()));
        }
    }
    ordered
}

/// Resolved CSS hex colors for every token in `theme_name` (or the active/system theme).
#[must_use]
pub fn get_resolved_theme_colors(theme_name: Option<&str>) -> BTreeMap<String, String> {
    let active_name = current_theme_name();
    let target = theme_name.or(active_name.as_deref()).unwrap_or(SYS_NAME);
    let theme = load_theme_result(target, None).unwrap_or_else(|_| default_theme().clone());
    let term = terminal_colors();
    theme
        .colors(&term)
        .into_iter()
        .map(|(token, color)| (token, color_to_hex(color)))
        .collect()
}

/// Whether `theme_name` (or the active/system theme) targets a light background.
#[must_use]
pub fn is_light_theme(theme_name: Option<&str>) -> bool {
    let active_name = current_theme_name();
    let target = theme_name.or(active_name.as_deref()).unwrap_or(SYS_NAME);
    load_theme_result(target, None)
        .ok()
        .and_then(|t| t.appearance())
        .is_some_and(|a| a == ThemeAppearance::Light)
}

/// Extract optional CSS `export.{pageBg,cardBg,infoBg}` overrides from a theme JSON document.
#[must_use]
pub fn get_theme_export_colors(theme_name: Option<&str>) -> ThemeExportColors {
    let active_name = current_theme_name();
    let target = theme_name.or(active_name.as_deref()).unwrap_or(SYS_NAME);
    if target == SYS_NAME {
        return ThemeExportColors::default();
    }
    let document: Option<JsonValue> = match target {
        "dark" => serde_json::from_str(DARK_JSON).ok(),
        "light" => serde_json::from_str(LIGHT_JSON).ok(),
        _ => {
            let custom_dir = custom_themes_dir();
            let path = Path::new(&custom_dir).join(format!("{target}.json"));
            std::fs::read_to_string(path)
                .ok()
                .and_then(|c| parse_theme_json_content(target, &c).ok())
        }
    };
    let Some(doc) = document else {
        return ThemeExportColors::default();
    };
    let Some(export) = doc.get("export") else {
        return ThemeExportColors::default();
    };
    let vars = doc.get("vars");
    let resolve = |field: &str| -> Option<String> {
        let val = export.get(field)?;
        let resolved = match val.as_str() {
            Some(alias) => resolve_var_ref(alias, vars)?,
            None => theme_color_value(val)?,
        };
        match resolved {
            ThemeColorValue::Index(index) => parse_color_index(index).ok().map(color_to_hex),
            ThemeColorValue::Text(s) => {
                if s.is_empty() {
                    None
                } else if s.to_ascii_lowercase().starts_with("okhsl(") {
                    parse_color(&s).ok().map(color_to_hex)
                } else {
                    Some(s)
                }
            }
        }
    };
    ThemeExportColors {
        page_bg: resolve("pageBg"),
        card_bg: resolve("cardBg"),
        info_bg: resolve("infoBg"),
    }
}

/// Language identifier for a file path extension.
#[must_use]
pub fn get_language_from_path(file_path: &str) -> Option<&'static str> {
    let ext = file_path.rsplit('.').next()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "py" => "python",
        "rb" => "ruby",
        "rs" => "rust",
        "go" => "go",
        "java" => "java",
        "kt" => "kotlin",
        "swift" => "swift",
        "dart" => "dart",
        "groovy" | "gradle" => "groovy",
        "nix" => "nix",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" => "cpp",
        "cs" => "csharp",
        "php" => "php",
        "sh" | "bash" | "zsh" => "bash",
        "fish" => "fish",
        "ps1" => "powershell",
        "sql" => "sql",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" => "scss",
        "sass" => "sass",
        "less" => "less",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "xml" => "xml",
        "md" | "markdown" => "markdown",
        "dockerfile" => "dockerfile",
        "makefile" => "makefile",
        "cmake" => "cmake",
        "lua" => "lua",
        "perl" => "perl",
        "r" => "r",
        "scala" => "scala",
        "clj" => "clojure",
        "ex" | "exs" => "elixir",
        "erl" => "erlang",
        "hs" => "haskell",
        "ml" => "ocaml",
        "vim" => "vim",
        "graphql" => "graphql",
        "proto" => "protobuf",
        "tf" | "hcl" => "hcl",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Custom theme files are read in `readdirSync` order, not filesystem order.
    #[test]
    fn custom_theme_files_are_read_in_readdir_order() {
        let root = std::env::temp_dir().join(format!("dpi-theme-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("the tree is creatable");
        // Created in reverse order: a filesystem that returns creation order would list `zeta` first.
        // Each file is a whole valid theme: a minimal `colors` map is refused by the validator, and a
        // refused file never reaches this list.
        for name in ["zeta", "mid", "alpha"] {
            let document =
                DARK_JSON.replace("\"name\": \"dark\"", &format!("\"name\": \"{name}\""));
            std::fs::write(root.join(format!("{name}.json")), document)
                .expect("the theme is writable");
        }

        let names: Vec<String> = custom_theme_infos(&root)
            .into_iter()
            .map(|info| info.name)
            .collect();
        assert_eq!(names, ["alpha", "mid", "zeta"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn both_embedded_themes_parse() {
        assert_eq!(available_themes(), vec!["dark", "light"]);
        for name in available_themes() {
            let theme = theme_by_name(name, TerminalColorMode::Truecolor)
                .unwrap_or_else(|| panic!("{name} builds"));
            assert_eq!(theme.name(), Some(name));
        }
    }

    #[test]
    fn a_background_token_lands_in_the_background_table() {
        let theme = default_theme();
        // `selectedBg` is the first background token in the table, so `bg` resolves it and `fg` does not.
        assert!(theme.bg_ansi("selectedBg").is_some());
        assert!(theme.fg_ansi("selectedBg").is_none());
        // And a foreground token the other way round.
        assert!(theme.fg_ansi("text").is_some());
        assert!(theme.bg_ansi("text").is_none());
    }

    #[test]
    fn fg_wraps_and_restores() {
        let theme = default_theme();
        let first_fg = THEME_TOKENS
            .iter()
            .find(|(_, descriptor)| {
                descriptor.slot
                    == crate::modes::interactive::theme::theme_tokens::ThemeSlot::Foreground
            })
            .map(|(token, _)| *token)
            .expect("the token table has a foreground token");
        let styled = theme.fg(first_fg, "x");
        assert!(styled.ends_with("\x1b[39m"), "got {styled:?}");
        assert!(styled.contains('x'));
    }

    #[test]
    fn an_unknown_token_leaves_the_text_alone() {
        // A theme that lacks a token must not panic on the render path.
        let theme = default_theme();
        assert_eq!(theme.fg("not_a_token", "x"), "x");
        assert_eq!(theme.bg("not_a_token", "x"), "x");
    }

    #[test]
    fn the_font_styles_are_the_sgr_sequences_chalk_emits() {
        let theme = default_theme();
        assert_eq!(theme.bold("x"), "\x1b[1mx\x1b[22m");
        assert_eq!(theme.italic("x"), "\x1b[3mx\x1b[23m");
        assert_eq!(theme.underline("x"), "\x1b[4mx\x1b[24m");
        assert_eq!(theme.inverse("x"), "\x1b[7mx\x1b[27m");
        assert_eq!(theme.strikethrough("x"), "\x1b[9mx\x1b[29m");
    }

    #[test]
    fn a_256_colour_index_is_accepted() {
        let document: JsonValue = serde_json::from_str(r#"{"text": "light.json"}"#).unwrap();
        // A numeric token value, as `dark.json` may use for a palette index.
        let numeric: JsonValue = serde_json::from_str(r#"{"text": 244}"#).unwrap();
        // The token's *value*, not the object containing it, is what the reader takes.
        assert_eq!(
            theme_color_value(numeric.get("text").unwrap()),
            Some(ThemeColorValue::Index(244))
        );
        let text = document.get("text").unwrap();
        assert_eq!(
            theme_color_value(text),
            Some(ThemeColorValue::Text("light.json".to_owned()))
        );
    }

    #[test]
    fn style_orders_opens_and_closes_correctly() {
        let theme = default_theme();
        let styled = theme.style(
            "x",
            None,
            None,
            ThemeStyle {
                bold: true,
                italic: true,
                ..ThemeStyle::default()
            },
        );
        // Opens in declaration order, closes in reverse, so the attributes nest.
        assert_eq!(styled, "\x1b[1m\x1b[3mx\x1b[23m\x1b[22m");
    }

    /// A theme file is held to the schema as it is read, which is what makes an invalid active theme
    /// fail and fall back instead of being painted from a document the original would refuse.
    #[test]
    fn a_theme_file_failing_the_schema_is_refused() {
        let root = std::env::temp_dir().join(format!("dpi-theme-validate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("the tree is creatable");

        let valid_path = root.join("valid.json");
        std::fs::write(
            &valid_path,
            DARK_JSON.replace("\"name\": \"dark\"", "\"name\": \"valid\""),
        )
        .expect("the theme is writable");
        let valid =
            load_theme_from_path(&valid_path.to_string_lossy(), None).expect("a valid theme loads");
        assert_eq!(valid.name(), Some("valid"));

        // `link` is not one of the 56 tokens, so the schema's `additionalProperties: false` refuses it.
        let invalid_path = root.join("invalid.json");
        std::fs::write(
            &invalid_path,
            DARK_JSON
                .replace("\"name\": \"dark\"", "\"name\": \"invalid\"")
                .replacen(
                    "\"colors\": {",
                    "\"colors\": {\n\t\t\"link\": \"#ffffff\",",
                    1,
                ),
        )
        .expect("the theme is writable");
        let invalid_path = invalid_path.to_string_lossy().into_owned();
        let error = load_theme_from_path(&invalid_path, None)
            .expect_err("a theme the schema refuses does not load");
        assert_eq!(
            error,
            format!(
                "Invalid theme \"{invalid_path}\":\n\n\nOther errors:\n  - /colors/link: schema is false\n  - /colors: must not have additional properties"
            )
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
