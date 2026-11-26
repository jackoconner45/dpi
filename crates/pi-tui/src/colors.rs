// The colour model, ported from packages/tui/src/colors.ts.
//
// A `Color` is a tagged union: an ANSI palette index, an sRGB triple, or an OKLCH triple. Every
// variant converts to sRGB, so colour math never fails. Constructors validate their arguments, and
// the original throws where this port returns `Err`; the accept/reject boundary is otherwise
// identical, including the normalization of hue into [0, 360).
//
// Two details decide whether the emitted bytes match the original:
//
//   * Rounding follows `Math.round` (see `crate::js_number::js_round`), which rounds halves toward
//     +Infinity. `f64::round` would round a `.5` channel down, which would change the hex string and
//     the truecolor sequence.
//   * `parseColor` is two regular expressions plus a hex pattern. The matcher below walks the same
//     grammar by hand - JavaScript whitespace, one optional `%` per channel, an optional trailing
//     `deg`, the exact number grammar - because a Rust regex would accept a different boundary.

use crate::js_number::{js_hypot, js_max, js_min, js_round};
use crate::oklab::{
    linear_srgb_to_rgb, okhsl_to_rgb, oklab_to_linear_srgb, rgb_to_okhsl, rgb_to_oklab,
};
use crate::terminal_colors::RgbColor;
use crate::transform::is_whitespace_char;

/// A concrete colour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Color {
    /// One of the 256 ANSI palette entries.
    Indexed(u8),
    /// An sRGB triple.
    Rgb(RgbColor),
    /// An OKLCH triple, the form theme files are written in.
    Oklch { l: f64, c: f64, h: f64 },
}

impl Color {
    /// The sRGB triple of the colour.
    ///
    /// Handy where only the channels matter, but the free functions mirror the original's exports,
    /// so most callers use those.
    pub fn to_rgb(self) -> RgbColor {
        color_to_rgb(self)
    }
}

/// How much of the 24-bit colour space the terminal can display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalColorMode {
    /// Only the 256-entry palette is addressable, so truecolor values are quantized.
    Palette256,
    /// Direct 24-bit colour.
    Truecolor,
}

/// The space `mix_colors` interpolates in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMixSpace {
    /// Perceptually even hue and lightness, the default in the original.
    Oklch,
    /// Straight sRGB channel interpolation.
    Srgb,
}

/// OKLCH channels: lightness 0-1, chroma 0 and up, hue in degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OklchChannels {
    /// Perceptual lightness, 0-1.
    pub l: f64,
    /// Chroma; 0 is gray. Chroma above the sRGB gamut is reduced on conversion.
    pub c: f64,
    /// Hue in degrees, in [0, 360).
    pub h: f64,
}

/// OKHSL channels: hue in degrees, saturation and lightness 0-1. Saturation is relative to the most
/// the sRGB gamut allows at that hue and lightness, so every value is in gamut.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OkhslChannels {
    /// Hue in degrees, in [0, 360).
    pub h: f64,
    /// Saturation relative to the gamut, 0-1.
    pub s: f64,
    /// Lightness, 0-1.
    pub l: f64,
}

/// The text attributes `style_text` can add, all off by default.
///
/// The original declares these as optional interface fields where absent and `false` behave the same,
/// so plain booleans carry the same meaning here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TextAttributes {
    /// Bold: SGR 1, reset by SGR 22.
    pub bold: bool,
    /// Dim: SGR 2, reset by SGR 22 together with bold, as the original does.
    pub dim: bool,
    /// Italic: SGR 3.
    pub italic: bool,
    /// Underline: SGR 4.
    pub underline: bool,
    /// Inverse: SGR 7.
    pub inverse: bool,
    /// Strikethrough: SGR 9.
    pub strikethrough: bool,
}

/// Attributes plus the colours to apply.
///
/// The original extends `TextAttributes`; Rust has no inheritance, so the attributes are held as one
/// field. Semantics are unchanged: `fg` and `bg` are applied only when present.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TextStyle {
    /// The text attributes to apply.
    pub attributes: TextAttributes,
    /// Foreground colour.
    pub fg: Option<Color>,
    /// Background colour.
    pub bg: Option<Color>,
}

impl TextStyle {
    /// Attributes only, with no colours.
    pub fn from_attributes(attributes: TextAttributes) -> Self {
        Self {
            attributes,
            fg: None,
            bg: None,
        }
    }
}

/// Construct an ANSI palette colour.
///
/// Errors when the index is not an integer from 0 to 255, matching the original's throw.
pub fn indexed_color(index: f64) -> Result<Color, String> {
    let valid = index.is_finite() && index.fract() == 0.0 && (0.0..=255.0).contains(&index);
    if !valid {
        return Err(format!(
            "ANSI color index must be an integer from 0 to 255: {index}"
        ));
    }
    Ok(Color::Indexed(index as u8))
}

/// Construct an sRGB colour from channels, which may be fractional.
///
/// Errors when a channel is not finite or lies outside 0-255, matching the original's throw.
pub fn rgb_color(r: f64, g: f64, b: f64) -> Result<Color, String> {
    for (name, value) in [("r", r), ("g", g), ("b", b)] {
        if !value.is_finite() {
            return Err(format!("{name} must be finite"));
        }
        if !(0.0..=255.0).contains(&value) {
            return Err(format!("{name} must be between 0 and 255: {value}"));
        }
    }
    Ok(Color::Rgb(RgbColor { r, g, b }))
}

/// Construct an OKLCH colour, normalizing the hue into [0, 360).
///
/// Errors when a channel is not finite, lightness is outside 0-1, or chroma is negative, matching
/// the original's throw.
pub fn oklch_color(l: f64, c: f64, h: f64) -> Result<Color, String> {
    for (name, value) in [("l", l), ("c", c), ("h", h)] {
        if !value.is_finite() {
            return Err(format!("{name} must be finite"));
        }
    }
    if !(0.0..=1.0).contains(&l) {
        return Err(format!("l must be between 0 and 1: {l}"));
    }
    if c < 0.0 {
        return Err(format!("c must not be negative: {c}"));
    }
    Ok(Color::Oklch {
        l,
        c,
        h: normalize_hue(h),
    })
}

/// `((h % 360) + 360) % 360`, keeping JavaScript's remainder so a negative hue wraps the same way.
fn normalize_hue(h: f64) -> f64 {
    ((h % 360.0) + 360.0) % 360.0
}

/// Construct an OKHSL colour, converting it to sRGB.
///
/// Errors when a channel is not finite or saturation or lightness is outside 0-1, matching the
/// original's throw. The result is an sRGB colour because OKHSL is defined by the sRGB gamut.
pub fn okhsl_color(h: f64, s: f64, l: f64) -> Result<Color, String> {
    for (name, value) in [("h", h), ("s", s), ("l", l)] {
        if !value.is_finite() {
            return Err(format!("{name} must be finite"));
        }
    }
    if !(0.0..=1.0).contains(&s) {
        return Err(format!("s must be between 0 and 1: {s}"));
    }
    if !(0.0..=1.0).contains(&l) {
        return Err(format!("l must be between 0 and 1: {l}"));
    }
    Ok(Color::Rgb(okhsl_to_rgb(h, s, l)))
}

/// Parse a colour from a palette index.
///
/// Errors for everything that is not an integer from 0 to 255, matching `parseColor(number)`.
pub fn parse_color_index(index: f64) -> Result<Color, String> {
    indexed_color(index)
}

/// Parse a colour from a hex, OKLCH or OKHSL literal.
///
/// Errors when the literal matches none of the forms, or when it matches one whose channels a
/// constructor rejects - the original parses first and throws from the constructor, so both are
/// errors here too.
pub fn parse_color(value: &str) -> Result<Color, String> {
    if let Some(color) = parse_hex_color(value) {
        return Ok(color);
    }
    if let Some(result) = parse_oklch_literal(value) {
        return result;
    }
    if let Some(result) = parse_okhsl_literal(value) {
        return result;
    }
    Err(format!("Invalid color value: {value}"))
}

/// `^#([\da-f]{3}|[\da-f]{6})$`: three digits expand by duplication, six are literal.
fn parse_hex_color(value: &str) -> Option<Color> {
    let digits = value.strip_prefix('#')?;
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let digits: Vec<char> = match digits.len() {
        3 => digits.chars().flat_map(|digit| [digit, digit]).collect(),
        6 => digits.chars().collect(),
        _ => return None,
    };
    let channel = |start: usize| {
        let text: String = digits[start..start + 2].iter().collect();
        u8::from_str_radix(&text, 16).expect("hexadecimal digits") as f64
    };
    Some(Color::Rgb(RgbColor {
        r: channel(0),
        g: channel(2),
        b: channel(4),
    }))
}

/// A cursor over an ASCII-lowercased literal that walks the same grammar the patterns spell out.
///
/// Characters, not bytes: `\s` includes multi-byte whitespace such as U+00A0 and U+3000, which
/// the patterns accept between channels. Lowercasing ASCII keeps the comparison simple, so
/// `oklch(`/`OKLCH(` and `deg`/`DEG` are one check; the original's `i` flag is ASCII-only too.
struct Literal {
    characters: Vec<char>,
    position: usize,
}

impl Literal {
    fn new(value: &str) -> Self {
        Self {
            characters: value.to_ascii_lowercase().chars().collect(),
            position: 0,
        }
    }

    /// `\s*`, using JavaScript's whitespace set rather than Rust's.
    fn skip_whitespace(&mut self) {
        while self
            .characters
            .get(self.position)
            .is_some_and(|ch| is_whitespace_char(*ch))
        {
            self.position += 1;
        }
    }

    /// Consume `keyword` if it is next.
    fn eat(&mut self, keyword: &str) -> bool {
        let keyword: Vec<char> = keyword.chars().collect();
        let end = self.position + keyword.len();
        if self.characters.len() >= end && self.characters[self.position..end] == keyword {
            self.position = end;
            true
        } else {
            false
        }
    }

    /// Consume `[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?` and return the literal's value.
    ///
    /// The consumed text is what `Number.parseFloat` receives in the original, so it is parsed
    /// directly instead of being rebuilt from the pieces.
    fn number(&mut self) -> Option<f64> {
        let start = self.position;
        let mut at = start;
        let at_char = |index: usize| self.characters.get(index).copied();
        if matches!(at_char(at), Some('+') | Some('-')) {
            at += 1;
        }
        let integer_start = at;
        while at_char(at).is_some_and(|ch| ch.is_ascii_digit()) {
            at += 1;
        }
        let mut digits = at - integer_start;
        if at_char(at) == Some('.') {
            at += 1;
            let fraction_start = at;
            while at_char(at).is_some_and(|ch| ch.is_ascii_digit()) {
                at += 1;
            }
            digits += at - fraction_start;
            // `\.\d+` needs a digit after the dot and `\d+\.\d*` needs one before it; both need one.
            if digits == 0 {
                return None;
            }
        } else if digits == 0 {
            return None;
        }
        if at_char(at) == Some('e') {
            let exponent_start = at;
            at += 1;
            if matches!(at_char(at), Some('+') | Some('-')) {
                at += 1;
            }
            let exponent_digits = at;
            while at_char(at).is_some_and(|ch| ch.is_ascii_digit()) {
                at += 1;
            }
            if at == exponent_digits {
                // The exponent group is optional, so a bare `e` is not part of the literal and the
                // remaining character has to be matched by the next part of the pattern.
                at = exponent_start;
            }
        }
        self.position = at;
        let text: String = self.characters[start..at].iter().collect();
        text.parse::<f64>().ok()
    }

    /// Whether the whole literal has been consumed, as the patterns' `$` requires.
    fn at_end(&self) -> bool {
        self.position == self.characters.len()
    }
}

/// `^oklch\(\s*(NUMBER)(%)?\s+(NUMBER)\s+(NUMBER)(?:deg)?\s*\)$`.
///
/// `None` means the literal is not an OKLCH literal at all; `Some(Err)` means it is one whose
/// channels a constructor rejects, which is the original's parse-then-throw.
fn parse_oklch_literal(value: &str) -> Option<Result<Color, String>> {
    let mut literal = Literal::new(value);
    if !literal.eat("oklch(") {
        return None;
    }
    literal.skip_whitespace();
    let lightness = literal.number()?;
    let lightness_percent = literal.eat("%");
    literal.skip_whitespace();
    let chroma = literal.number()?;
    literal.skip_whitespace();
    let hue = literal.number()?;
    literal.eat("deg");
    literal.skip_whitespace();
    if !literal.eat(")") || !literal.at_end() {
        return None;
    }
    let lightness = if lightness_percent {
        lightness / 100.0
    } else {
        lightness
    };
    Some(oklch_color(lightness, chroma, hue))
}

/// `^okhsl\(\s*(NUMBER)(?:deg)?\s+(NUMBER)(%)?\s+(NUMBER)(%)?\s*\)$`.
fn parse_okhsl_literal(value: &str) -> Option<Result<Color, String>> {
    let mut literal = Literal::new(value);
    if !literal.eat("okhsl(") {
        return None;
    }
    literal.skip_whitespace();
    let hue = literal.number()?;
    literal.eat("deg");
    literal.skip_whitespace();
    let saturation = literal.number()?;
    let saturation_percent = literal.eat("%");
    literal.skip_whitespace();
    let lightness = literal.number()?;
    let lightness_percent = literal.eat("%");
    literal.skip_whitespace();
    if !literal.eat(")") || !literal.at_end() {
        return None;
    }
    let saturation = if saturation_percent {
        saturation / 100.0
    } else {
        saturation
    };
    let lightness = if lightness_percent {
        lightness / 100.0
    } else {
        lightness
    };
    Some(okhsl_color(hue, saturation, lightness))
}

/// The 16 ANSI palette colours, in palette order.
const BASIC_COLORS: [RgbColor; 16] = [
    RgbColor {
        r: 0.0,
        g: 0.0,
        b: 0.0,
    },
    RgbColor {
        r: 128.0,
        g: 0.0,
        b: 0.0,
    },
    RgbColor {
        r: 0.0,
        g: 128.0,
        b: 0.0,
    },
    RgbColor {
        r: 128.0,
        g: 128.0,
        b: 0.0,
    },
    RgbColor {
        r: 0.0,
        g: 0.0,
        b: 128.0,
    },
    RgbColor {
        r: 128.0,
        g: 0.0,
        b: 128.0,
    },
    RgbColor {
        r: 0.0,
        g: 128.0,
        b: 128.0,
    },
    RgbColor {
        r: 192.0,
        g: 192.0,
        b: 192.0,
    },
    RgbColor {
        r: 128.0,
        g: 128.0,
        b: 128.0,
    },
    RgbColor {
        r: 255.0,
        g: 0.0,
        b: 0.0,
    },
    RgbColor {
        r: 0.0,
        g: 255.0,
        b: 0.0,
    },
    RgbColor {
        r: 255.0,
        g: 255.0,
        b: 0.0,
    },
    RgbColor {
        r: 0.0,
        g: 0.0,
        b: 255.0,
    },
    RgbColor {
        r: 255.0,
        g: 0.0,
        b: 255.0,
    },
    RgbColor {
        r: 0.0,
        g: 255.0,
        b: 255.0,
    },
    RgbColor {
        r: 255.0,
        g: 255.0,
        b: 255.0,
    },
];

/// The six levels of the 6x6x6 colour cube.
const CUBE_VALUES: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// The 24 grayscale levels, spaced by 10 from 8.
const GRAY_VALUES: [u8; 24] = [
    8, 18, 28, 38, 48, 58, 68, 78, 88, 98, 108, 118, 128, 138, 148, 158, 168, 178, 188, 198, 208,
    218, 228, 238,
];

/// The sRGB channels of an ANSI palette entry: the 16 basics, then the cube, then the grays.
fn indexed_to_rgb(index: u8) -> RgbColor {
    if index < 16 {
        return BASIC_COLORS[index as usize];
    }
    if index < 232 {
        let cube_index = (index - 16) as usize;
        return RgbColor {
            r: CUBE_VALUES[cube_index / 36] as f64,
            g: CUBE_VALUES[(cube_index % 36) / 6] as f64,
            b: CUBE_VALUES[cube_index % 6] as f64,
        };
    }
    let gray = (8 + (index as u16 - 232) * 10) as f64;
    RgbColor {
        r: gray,
        g: gray,
        b: gray,
    }
}

/// Whether a linear sRGB triple is inside the gamut, allowing the original's 1e-7 slack.
fn is_in_srgb_gamut(linear: [f64; 3]) -> bool {
    const EPSILON: f64 = 1e-7;
    linear
        .iter()
        .all(|channel| (-EPSILON..=1.0 + EPSILON).contains(channel))
}

/// Convert an OKLCH triple to sRGB, reducing chroma by bisection until it fits the gamut.
fn oklch_to_rgb(l: f64, c: f64, h: f64) -> RgbColor {
    // Gamut mapping keeps the hue fixed, so its direction is computed once and scaled by chroma.
    let radians = (h * std::f64::consts::PI) / 180.0;
    let cos = radians.cos();
    let sin = radians.sin();
    let at_chroma = |chroma: f64| oklab_to_linear_srgb([l, chroma * cos, chroma * sin]);

    let direct = at_chroma(c);
    if is_in_srgb_gamut(direct) {
        return linear_srgb_to_rgb(direct);
    }

    // Reduce chroma until the colour fits. The achromatic colour is always in gamut, so it is the
    // fallback when no bisection step fits, e.g. `oklch(100% 0.3 150)` must map to white.
    let mut linear = at_chroma(0.0);
    let mut low = 0.0;
    let mut high = c;
    for _ in 0..20 {
        let chroma = (low + high) / 2.0;
        let candidate = at_chroma(chroma);
        if is_in_srgb_gamut(candidate) {
            low = chroma;
            linear = candidate;
        } else {
            high = chroma;
        }
    }
    linear_srgb_to_rgb(linear)
}

/// The sRGB triple of a colour.
pub fn color_to_rgb(color: Color) -> RgbColor {
    match color {
        Color::Indexed(index) => indexed_to_rgb(index),
        Color::Rgb(rgb) => rgb,
        Color::Oklch { l, c, h } => oklch_to_rgb(l, c, h),
    }
}

/// The OKLCH channels of a colour, going through sRGB for the other variants.
pub fn color_to_oklch(color: Color) -> OklchChannels {
    if let Color::Oklch { l, c, h } = color {
        return OklchChannels { l, c, h };
    }
    let [l, a, b] = rgb_to_oklab(color_to_rgb(color));
    OklchChannels {
        l,
        c: js_hypot(a, b),
        h: ((b.atan2(a) * 180.0) / std::f64::consts::PI + 360.0) % 360.0,
    }
}

/// The OKHSL channels of a colour, going through sRGB for the other variants.
pub fn color_to_okhsl(color: Color) -> OkhslChannels {
    let [h, s, l] = rgb_to_okhsl(color_to_rgb(color));
    OkhslChannels { h, s, l }
}

/// The colour as `#rrggbb`, on the rounded channels as the original emits it.
pub fn color_to_hex(color: Color) -> String {
    let (r, g, b) = color_to_rgb(color).rounded();
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Blend two colours by `amount` (0 gives the first, 1 the second).
///
/// In OKLCH the hue is interpolated the short way around the wheel; a gray's hue is undefined, so it
/// borrows the other colour's hue. Errors when `amount` is not finite or outside 0-1, matching the
/// original's throw.
pub fn mix_colors(
    first: Color,
    second: Color,
    amount: f64,
    space: ColorMixSpace,
) -> Result<Color, String> {
    let amount_type = if amount.is_finite() {
        Ok(())
    } else {
        Err("amount must be finite".to_string())
    };
    amount_type?;
    if !(0.0..=1.0).contains(&amount) {
        return Err(format!("amount must be between 0 and 1: {amount}"));
    }

    if space == ColorMixSpace::Srgb {
        let a = color_to_rgb(first);
        let b = color_to_rgb(second);
        return rgb_color(
            a.r + (b.r - a.r) * amount,
            a.g + (b.g - a.g) * amount,
            a.b + (b.b - a.b) * amount,
        );
    }

    let a = color_to_oklch(first);
    let b = color_to_oklch(second);
    // A colour with no visible chroma has no meaningful hue, so it borrows the other one instead of
    // rotating through an arbitrary angle. The threshold is the original's 1e-7, deliberately looser
    // than `CHANNEL_EPSILON`: it has to catch the floating-point dust `atan2` leaves on a gray, which
    // is larger than the noise between two libms.
    const ACHROMATIC_CHROMA: f64 = 1e-7;
    let first_hue = if a.c < ACHROMATIC_CHROMA { b.h } else { a.h };
    let second_hue = if b.c < ACHROMATIC_CHROMA {
        first_hue
    } else {
        b.h
    };
    let hue_delta = ((second_hue - first_hue + 540.0) % 360.0) - 180.0;
    oklch_color(
        a.l + (b.l - a.l) * amount,
        a.c + (b.c - a.c) * amount,
        first_hue + hue_delta * amount,
    )
}

/// Index of the value nearest `target`, the first one on a tie.
fn find_closest(values: &[u8], target: f64) -> usize {
    let mut closest_index = 0;
    let mut closest_distance = f64::INFINITY;
    for (index, value) in values.iter().enumerate() {
        let distance = (target - *value as f64).abs();
        if distance < closest_distance {
            closest_index = index;
            closest_distance = distance;
        }
    }
    closest_index
}

/// Perceptually weighted squared distance, weighted as the original does.
fn color_distance(first: RgbColor, second: RgbColor) -> f64 {
    let dr = first.r - second.r;
    let dg = first.g - second.g;
    let db = first.b - second.b;
    dr * dr * 0.299 + dg * dg * 0.587 + db * db * 0.114
}

/// Quantize an sRGB triple to the palette: a colour-cube entry, or a gray when it is nearly gray.
fn rgb_to_ansi256(color: RgbColor) -> u8 {
    let r_index = find_closest(&CUBE_VALUES, color.r);
    let g_index = find_closest(&CUBE_VALUES, color.g);
    let b_index = find_closest(&CUBE_VALUES, color.b);
    let cube_color = RgbColor {
        r: CUBE_VALUES[r_index] as f64,
        g: CUBE_VALUES[g_index] as f64,
        b: CUBE_VALUES[b_index] as f64,
    };
    let cube_index = 16 + 36 * r_index as u16 + 6 * g_index as u16 + b_index as u16;

    let gray = js_round(0.299 * color.r + 0.587 * color.g + 0.114 * color.b);
    let gray_offset = find_closest(&GRAY_VALUES, gray);
    let gray_value = GRAY_VALUES[gray_offset] as f64;
    let grayscale = RgbColor {
        r: gray_value,
        g: gray_value,
        b: gray_value,
    };
    // The gray ramp only wins for near-gray colours that are closer to it than to the cube.
    let spread =
        js_max(js_max(color.r, color.g), color.b) - js_min(js_min(color.r, color.g), color.b);
    if spread < 10.0 && color_distance(color, grayscale) < color_distance(color, cube_color) {
        return 232 + gray_offset as u8;
    }
    cube_index as u8
}

/// The SGR sequence selecting a colour as foreground or background.
fn color_ansi(color: Color, mode: TerminalColorMode, background: bool) -> String {
    let layer = if background { 48 } else { 38 };
    if let Color::Indexed(index) = color {
        // Palette entries stay palette entries even in truecolor mode, as in the original.
        return format!("\x1b[{layer};5;{index}m");
    }

    let rgb = color_to_rgb(color);
    if mode == TerminalColorMode::Truecolor {
        let (r, g, b) = rgb.rounded();
        return format!("\x1b[{layer};2;{r};{g};{b}m");
    }
    format!("\x1b[{layer};5;{}m", rgb_to_ansi256(rgb))
}

/// The SGR sequence that makes `color` the foreground.
pub fn foreground_ansi(color: Color, mode: TerminalColorMode) -> String {
    color_ansi(color, mode, false)
}

/// The SGR sequence that makes `color` the background.
pub fn background_ansi(color: Color, mode: TerminalColorMode) -> String {
    color_ansi(color, mode, true)
}

/// Style text with attributes and colours.
pub fn style_text(text: &str, options: &TextStyle, mode: TerminalColorMode) -> String {
    let fg = options.fg.map(|color| foreground_ansi(color, mode));
    let bg = options.bg.map(|color| background_ansi(color, mode));
    style_text_with_ansi(text, fg.as_deref(), bg.as_deref(), &options.attributes)
}

/// Like `style_text`, but with precomputed colour escape sequences, e.g. cached theme colours.
///
/// Colours in `options` are ignored, matching the original's signature. An empty sequence means
/// "none": the original tests truthiness, so `Some("")` adds nothing.
pub fn style_text_with_ansi(
    text: &str,
    fg_ansi: Option<&str>,
    bg_ansi: Option<&str>,
    options: &TextAttributes,
) -> String {
    // Resets are prepended so they close in reverse order of the opening sequences.
    let mut prefix = String::new();
    let mut suffix = String::new();
    if let Some(sequence) = fg_ansi.filter(|sequence| !sequence.is_empty()) {
        prefix.push_str(sequence);
        suffix = "\x1b[39m".to_string();
    }
    if let Some(sequence) = bg_ansi.filter(|sequence| !sequence.is_empty()) {
        prefix.push_str(sequence);
        // Background resets come before the foreground reset, so both close in reverse order.
        suffix = format!("\x1b[49m{suffix}");
    }
    if options.bold {
        prefix.push_str("\x1b[1m");
    }
    if options.dim {
        prefix.push_str("\x1b[2m");
    }
    if options.bold || options.dim {
        // One reset closes both intensities, whichever were opened.
        suffix = format!("\x1b[22m{suffix}");
    }
    if options.italic {
        prefix.push_str("\x1b[3m");
        suffix = format!("\x1b[23m{suffix}");
    }
    if options.underline {
        prefix.push_str("\x1b[4m");
        suffix = format!("\x1b[24m{suffix}");
    }
    if options.inverse {
        prefix.push_str("\x1b[7m");
        suffix = format!("\x1b[27m{suffix}");
    }
    if options.strikethrough {
        prefix.push_str("\x1b[9m");
        suffix = format!("\x1b[29m{suffix}");
    }
    format!("{prefix}{text}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hue_is_normalized_into_range() {
        for (input, expected) in [(360.0, 0.0), (-30.0, 330.0), (720.0, 0.0), (-750.0, 330.0)] {
            match oklch_color(0.5, 0.2, input) {
                Ok(Color::Oklch { h, .. }) => assert_eq!(h, expected, "hue {input}"),
                other => panic!("oklch_color(0.5, 0.2, {input}) returned {other:?}"),
            }
        }
    }

    #[test]
    fn palette_cube_and_grays_are_contiguous() {
        assert_eq!(indexed_to_rgb(16).r, 0.0);
        assert_eq!(indexed_to_rgb(231).b, 255.0);
        assert_eq!(indexed_to_rgb(232).r, 8.0);
        assert_eq!(indexed_to_rgb(255).r, 238.0);
    }

    #[test]
    fn style_suffix_closes_in_reverse_order() {
        let style = TextStyle {
            attributes: TextAttributes {
                bold: true,
                italic: true,
                ..TextAttributes::default()
            },
            fg: Some(Color::Indexed(1)),
            bg: Some(Color::Indexed(4)),
        };
        assert_eq!(
            style_text("x", &style, TerminalColorMode::Palette256),
            "\x1b[38;5;1m\x1b[48;5;4m\x1b[1m\x1b[3mx\x1b[23m\x1b[22m\x1b[49m\x1b[39m"
        );
    }
}
