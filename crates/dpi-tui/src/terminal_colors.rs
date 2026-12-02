// Terminal colour reporting, ported from packages/tui/src/terminal-colors.ts.
//
// Terminals report their default foreground (OSC 10), background (OSC 11) and palette entries
// (OSC 4) as escape sequences. Three encodings exist in the wild: `#rrggbb`, 12-digit
// `#rrrrggggbbbb` (four hex digits per channel), and `rgb:rr/gg/bb` with one to four digits per
// channel, so each channel's digits are scaled by the largest value that digit count can hold.
//
// `RgbColor` is also the colour model's sRGB type, so it lives here and `colors.rs` reuses it. Its
// channels are `f64`, not `u8` as one would expect from a wire format: the original stores them as
// JavaScript numbers and `mixColors(..., "srgb")` returns fractional channels, which `colorToHex`
// then rounds. Truncating to `u8` at that boundary turns `#c2f1c7` into `#c1f1c7`, so the channels
// keep the fraction and only the encoders round, exactly where the original does.

use crate::js_number::js_round;
use crate::js_string::trim;

/// An sRGB colour, as the terminal and the colour model both use it.
///
/// Channels are normally whole numbers from 0 to 255, but interpolated colours keep the fraction the
/// original keeps. Use [`RgbColor::rounded`] where bytes are wanted.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RgbColor {
    /// Red channel, 0-255.
    pub r: f64,
    /// Green channel, 0-255.
    pub g: f64,
    /// Blue channel, 0-255.
    pub b: f64,
}

impl RgbColor {
    /// The channels rounded to 8-bit bytes, as the ANSI encoders emit them.
    pub fn rounded(self) -> (u8, u8, u8) {
        (
            js_round(self.r) as u8,
            js_round(self.g) as u8,
            js_round(self.b) as u8,
        )
    }
}

/// The terminal's theme, as reported by an OSC 997 reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalColorScheme {
    /// Light background, dark text.
    Dark,
    /// Dark background, light text.
    Light,
}

/// Colours the terminal reports for its current theme.
///
/// Each field stays `None` until a reply reports it; the palette stays unset unless the terminal
/// reports all 16 entries.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TerminalColors {
    /// Default foreground (OSC 10).
    pub foreground: Option<RgbColor>,
    /// Default background (OSC 11).
    pub background: Option<RgbColor>,
    /// ANSI colours 0-15 (OSC 4). Only set when the terminal reported all 16.
    pub palette: Option<Vec<RgbColor>>,
}

/// Which OSC color reply this is: the default foreground, the default background, or a palette index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OscColorTarget {
    /// OSC 10.
    Foreground,
    /// OSC 11.
    Background,
    /// OSC 4 with this palette index.
    Palette(u16),
}

/// A parsed OSC color reply: what it targets and, if its color parses, the color.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OscColorResponse {
    /// What the reply reports.
    pub target: OscColorTarget,
    /// The reported colour, or `None` when the reply's value does not parse.
    pub rgb: Option<RgbColor>,
}

/// Parse an OSC 10, 11, or 4 color reply.
///
/// Returns `None` when `data` is not such a reply. The `rgb` field of the result is `None` when it
/// is a reply with an unparseable colour, which the caller distinguishes from no reply at all.
pub fn parse_osc_color_response(data: &str) -> Option<OscColorResponse> {
    let (target, value) = split_osc_color_response(data)?;
    Some(OscColorResponse {
        target,
        rgb: parse_osc_color_value(value),
    })
}

/// Parse an OSC 997 color-scheme report.
///
/// The pattern demands one or more complete replies and nothing else, so a reply followed by a
/// newline is not a report; the last reply decides the scheme.
pub fn parse_terminal_color_scheme_report(data: &str) -> Option<TerminalColorScheme> {
    let mut rest = data;
    let mut scheme = None;
    while !rest.is_empty() {
        let reply = rest
            .strip_prefix("\x1b[?997;1n")
            .map(|tail| (TerminalColorScheme::Dark, tail))
            .or_else(|| {
                rest.strip_prefix("\x1b[?997;2n")
                    .map(|tail| (TerminalColorScheme::Light, tail))
            })?;
        scheme = Some(reply.0);
        rest = reply.1;
    }
    scheme
}

/// Split `data` into the reply's target and its raw colour value.
///
/// Mirrors `^\x1b\](?:(1[01])|4;(\d{1,3}));([^\x07\x1b]*)(?:\x07|\x1b\\)$`: a reply is exactly one
/// OSC introducer with that parameter, a payload without BEL or ESC, and a BEL or ST terminator.
fn split_osc_color_response(data: &str) -> Option<(OscColorTarget, &str)> {
    let body = data.strip_prefix("\x1b]")?;
    // The payload pattern excludes BEL and ESC, so the first of either ends the payload.
    let payload_end = body.find(['\u{0007}', '\u{001b}']).unwrap_or(body.len());
    let terminator = &body[payload_end..];
    if terminator != "\u{0007}" && terminator != "\u{001b}\\" {
        return None;
    }

    // Both parameter forms end at a `;` that has to sit inside the payload: `10`, `11`, or `4;N`.
    let parameter_end = if let Some(index) = body.strip_prefix("4;") {
        index.find(';').map(|at| at + 2)
    } else {
        body.find(';')
    };
    let parameter_end = parameter_end?;
    if parameter_end > payload_end {
        return None;
    }
    let params = &body[..parameter_end];
    let payload = &body[parameter_end + 1..payload_end];

    let target = if params == "10" {
        OscColorTarget::Foreground
    } else if params == "11" {
        OscColorTarget::Background
    } else {
        let index = params.strip_prefix("4;")?;
        // `\d{1,3}` accepts leading zeros but not a sign or an empty string.
        if index.is_empty() || index.len() > 3 || !index.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        OscColorTarget::Palette(index.parse::<u16>().ok()?)
    };
    Some((target, payload))
}

/// Parse a colour value in any of the encodings OSC replies use.
fn parse_osc_color_value(raw_value: &str) -> Option<RgbColor> {
    let value = trim(raw_value);
    if let Some(hex) = value.strip_prefix('#') {
        if hex.len() == 6 {
            return hex_to_rgb(hex);
        }
        if hex.len() == 12 {
            return Some(RgbColor {
                r: parse_osc_hex_channel(&hex[0..4])?,
                g: parse_osc_hex_channel(&hex[4..8])?,
                b: parse_osc_hex_channel(&hex[8..12])?,
            });
        }
        return None;
    }

    // `rgba?:` is optional, so `cdcd/0000/0000` is accepted as well as `rgb:cdcd/0000/0000`.
    let rgb_value = strip_srgb_prefix(value);
    let mut channels = rgb_value.split('/');
    let (Some(red), Some(green), Some(blue)) = (channels.next(), channels.next(), channels.next())
    else {
        return None;
    };
    // A fourth channel means the payload is not one of these encodings.
    if channels.next().is_some() {
        return None;
    }
    Some(RgbColor {
        r: parse_osc_hex_channel(red)?,
        g: parse_osc_hex_channel(green)?,
        b: parse_osc_hex_channel(blue)?,
    })
}

/// Remove a leading `rgb:` or `rgba:`, case-insensitively.
fn strip_srgb_prefix(value: &str) -> &str {
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("rgba:") {
        &value[5..]
    } else if lower.starts_with("rgb:") {
        &value[4..]
    } else {
        value
    }
}

/// Whether the text is one or more hexadecimal digits, as `^[0-9a-f]+$` requires.
fn is_hex(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Scale a 1-4 digit hex channel to 0-255 by the largest value that digit count can hold.
///
/// `ff` maps to 255 and `ffff` to 255 as well, which is why the same code serves both encodings.
fn parse_osc_hex_channel(channel: &str) -> Option<f64> {
    if channel.len() > 4 || !is_hex(channel) {
        return None;
    }
    let value = u32::from_str_radix(channel, 16).ok()?;
    let max = 16u32.pow(channel.len() as u32) - 1;
    Some(js_round((value as f64 / max as f64) * 255.0))
}

/// `#rrggbb` payload to channels.
fn hex_to_rgb(hex: &str) -> Option<RgbColor> {
    if hex.len() != 6 || !is_hex(hex) {
        return None;
    }
    let channel = |range: std::ops::Range<usize>| {
        u8::from_str_radix(&hex[range], 16).expect("hexadecimal digits") as f64
    };
    Some(RgbColor {
        r: channel(0..2),
        g: channel(2..4),
        b: channel(4..6),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_and_rgb_encodings_agree() {
        let white = RgbColor {
            r: 255.0,
            g: 255.0,
            b: 255.0,
        };
        for reply in [
            "\x1b]10;#ffffff\x07",
            "\x1b]10;rgb:ffff/ffff/ffff\x1b\\",
            "\x1b]10;#ffffffffffff\x07",
            "\x1b]10;rgb:f/f/f\x07",
            "\x1b]10;rgba:ff/ff/ff\x07",
        ] {
            assert_eq!(
                parse_osc_color_response(reply).and_then(|response| response.rgb),
                Some(white)
            );
        }
    }

    #[test]
    fn palette_index_is_parsed() {
        let response = parse_osc_color_response("\x1b]4;255;#abcdef\x07").expect("reply");
        assert_eq!(response.target, OscColorTarget::Palette(255));
    }

    #[test]
    fn scheme_report_needs_a_complete_reply() {
        assert_eq!(
            parse_terminal_color_scheme_report("\x1b[?997;2n"),
            Some(TerminalColorScheme::Light)
        );
        assert_eq!(parse_terminal_color_scheme_report("\x1b[?997;1n "), None);
        assert_eq!(parse_terminal_color_scheme_report(""), None);
    }
}
