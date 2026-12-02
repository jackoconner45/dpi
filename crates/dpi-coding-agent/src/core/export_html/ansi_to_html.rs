// ANSI escape sequences to inline-styled HTML, for the exported transcript.
//
// `core/export-html/ansi-to-html.ts` is a scanner, not a parser: it walks the text once, turns SGR
// codes into a style, drops every other escape sequence, and wraps the text between them in spans
// and links. This is the same scanner over bytes. The one difference is that indices are byte
// offsets rather than UTF-16 code units, which no caller can observe because every escape character
// the scanner looks for is ASCII.
//
// The regexes become an explicit matcher ([`next_escape`]) that tries the same four alternatives in
// the same order, because the order decides the result: an SGR sequence also fits the generic CSI
// alternative, and only the first alternative keeps its parameters.

/// The 16-colour palette, as the CSS hex values the converter inlines.
const ANSI_COLORS: [&str; 16] = [
    "#000000", // 0: black
    "#800000", // 1: red
    "#008000", // 2: green
    "#808000", // 3: yellow
    "#000080", // 4: blue
    "#800080", // 5: magenta
    "#008080", // 6: cyan
    "#c0c0c0", // 7: white
    "#808080", // 8: bright black
    "#ff0000", // 9: bright red
    "#00ff00", // 10: bright green
    "#ffff00", // 11: bright yellow
    "#0000ff", // 12: bright blue
    "#ff00ff", // 13: bright magenta
    "#00ffff", // 14: bright cyan
    "#ffffff", // 15: bright white
];

/// A run of text's resolved styling.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TextStyle {
    fg: Option<String>,
    bg: Option<String>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
}

impl TextStyle {
    /// Whether any attribute is set, which decides whether a span is emitted at all.
    fn has_style(&self) -> bool {
        self.fg.is_some()
            || self.bg.is_some()
            || self.bold
            || self.dim
            || self.italic
            || self.underline
    }

    /// The `style` attribute's value, in the original's fixed part order.
    fn to_inline_css(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(fg) = &self.fg {
            parts.push(format!("color:{fg}"));
        }
        if let Some(bg) = &self.bg {
            parts.push(format!("background-color:{bg}"));
        }
        if self.bold {
            parts.push("font-weight:bold".to_owned());
        }
        if self.dim {
            parts.push("opacity:0.6".to_owned());
        }
        if self.italic {
            parts.push("font-style:italic".to_owned());
        }
        if self.underline {
            parts.push("text-decoration:underline".to_owned());
        }
        parts.join(";")
    }
}

/// The escape sequences the converter recognises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Escape<'a> {
    /// `ESC [ <digits and semicolons> m`, carrying its parameter text.
    Sgr(&'a str),
    /// Any other CSI sequence, dropped.
    Csi,
    /// `ESC ] <payload> BEL` or `ESC ] <payload> ESC \`, carrying its payload.
    Osc(&'a str),
    /// `ESC _ <payload> BEL` or `ESC _ <payload> ESC \`, dropped.
    Apc,
}

/// One matched sequence, where it starts, and where the text resumes after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Matched<'a> {
    start: usize,
    escape: Escape<'a>,
    end: usize,
}

/// Escapes the five characters that would otherwise be markup.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#039;"),
            other => out.push(other),
        }
    }
    out
}

/// A 256-colour index as a CSS hex value, or `None` when it names no palette entry.
///
/// Indexes 16-231 are the 6x6x6 cube and 232-255 the grayscale ramp. A negative index names no
/// entry, and then the original's `ANSI_COLORS[index]` is `undefined`, which every consumer here
/// reads as "no colour" - hence `None` rather than an error.
fn color_256_to_hex(index: i64) -> Option<String> {
    if index < 16 {
        return usize::try_from(index)
            .ok()
            .and_then(|slot| ANSI_COLORS.get(slot))
            .map(|hex| (*hex).to_owned());
    }

    if index < 232 {
        let cube_index = index - 16;
        let component = |value: i64| if value == 0 { 0 } else { 55 + value * 40 };
        let red = component(cube_index / 36);
        let green = component((cube_index % 36) / 6);
        let blue = component(cube_index % 6);
        return Some(format!("#{red:02x}{green:02x}{blue:02x}"));
    }

    // The grayscale ramp, 24 shades from 8 to 238 in steps of 10. The original pads the hex to two
    // digits but not to a fixed width, so an out-of-range index writes a wider value; `{:02x}`
    // reproduces that (a minimum width, not a maximum).
    let gray = 8 + (index - 232) * 10;
    Some(format!("#{gray:02x}{gray:02x}{gray:02x}"))
}

/// `Number.parseInt(part, 10) || 0`: a leading sign and digits, and anything else means zero.
///
/// The `|| 0` is what makes an empty parameter - `ESC [ m`, which means "reset" - a zero, and it is
/// also what turns a non-numeric parameter into a zero.
fn parse_sgr_param(part: &str) -> i64 {
    let trimmed = part.trim_start();
    let (sign, digits) = match trimmed.as_bytes().first() {
        Some(b'-') => (-1i64, &trimmed[1..]),
        Some(b'+') => (1i64, &trimmed[1..]),
        _ => (1i64, trimmed),
    };
    let end = digits
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return 0;
    }
    // `parseInt` saturates to Infinity on absurdly long input, and the SGR codes that matter are
    // small; a saturating parse keeps the value in range for the comparisons below.
    digits[..end]
        .parse::<i64>()
        .map_or(i64::MAX, |value| value.saturating_mul(sign))
}

/// Applies one SGR parameter list to the running style.
fn apply_sgr_code(params: &[i64], style: &mut TextStyle) {
    let mut index = 0usize;
    while index < params.len() {
        let code = params[index];
        match code {
            0 => *style = TextStyle::default(),
            1 => style.bold = true,
            2 => style.dim = true,
            3 => style.italic = true,
            4 => style.underline = true,
            22 => {
                style.bold = false;
                style.dim = false;
            }
            23 => style.italic = false,
            24 => style.underline = false,
            30..=37 => {
                style.fg = ANSI_COLORS
                    .get((code - 30) as usize)
                    .map(|hex| (*hex).to_owned())
            }
            38 => {
                if params.get(index + 1) == Some(&5) && params.len() > index + 2 {
                    style.fg = color_256_to_hex(params[index + 2]);
                    index += 2;
                } else if params.get(index + 1) == Some(&2) && params.len() > index + 4 {
                    style.fg = Some(format!(
                        "rgb({},{},{})",
                        params[index + 2],
                        params[index + 3],
                        params[index + 4]
                    ));
                    index += 4;
                }
            }
            39 => style.fg = None,
            40..=47 => {
                style.bg = ANSI_COLORS
                    .get((code - 40) as usize)
                    .map(|hex| (*hex).to_owned())
            }
            48 => {
                if params.get(index + 1) == Some(&5) && params.len() > index + 2 {
                    style.bg = color_256_to_hex(params[index + 2]);
                    index += 2;
                } else if params.get(index + 1) == Some(&2) && params.len() > index + 4 {
                    style.bg = Some(format!(
                        "rgb({},{},{})",
                        params[index + 2],
                        params[index + 3],
                        params[index + 4]
                    ));
                    index += 4;
                }
            }
            49 => style.bg = None,
            90..=97 => {
                style.fg = ANSI_COLORS
                    .get((code - 90 + 8) as usize)
                    .map(|hex| (*hex).to_owned());
            }
            100..=107 => {
                style.bg = ANSI_COLORS
                    .get((code - 100 + 8) as usize)
                    .map(|hex| (*hex).to_owned());
            }
            // Every other code is ignored, as the original's fallthrough does.
            _ => {}
        }
        index += 1;
    }
}

/// The parameters of an SGR sequence: `ESC [ m` means one zero, not zero parameters.
fn sgr_params(param_text: &str) -> Vec<i64> {
    if param_text.is_empty() {
        return vec![0];
    }
    param_text.split(';').map(parse_sgr_param).collect()
}

/// The end of an OSC or APC payload: the index of its terminator, or `None` when it is unterminated.
///
/// A payload ends at BEL, or at `ESC \`. An unterminated sequence is not a match at all, which is
/// why the payload cannot contain a bare `ESC`.
fn payload_end(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut cursor = from;
    while cursor < bytes.len() {
        match bytes[cursor] {
            0x07 => return Some((cursor, cursor + 1)),
            0x1b => {
                return (bytes.get(cursor + 1) == Some(&b'\\')).then_some((cursor, cursor + 2));
            }
            _ => cursor += 1,
        }
    }
    None
}

/// The next recognised escape sequence at or after `from`.
fn next_escape(text: &str, from: usize) -> Option<Matched<'_>> {
    let bytes = text.as_bytes();
    let mut cursor = from;
    while cursor < bytes.len() {
        if bytes[cursor] != 0x1b {
            cursor += 1;
            continue;
        }
        match bytes.get(cursor + 1) {
            Some(b'[') => {
                // SGR first: the parameters are digits and semicolons up to `m`.
                let mut scan = cursor + 2;
                while scan < bytes.len() && (bytes[scan].is_ascii_digit() || bytes[scan] == b';') {
                    scan += 1;
                }
                if bytes.get(scan) == Some(&b'm') {
                    return Some(Matched {
                        start: cursor,
                        escape: Escape::Sgr(&text[cursor + 2..scan]),
                        end: scan + 1,
                    });
                }
                // Any other CSI sequence: parameters 0x30-0x3f, intermediates 0x20-0x2f, one final
                // byte 0x40-0x7e.
                let mut scan = cursor + 2;
                while scan < bytes.len() && (0x30..=0x3f).contains(&bytes[scan]) {
                    scan += 1;
                }
                while scan < bytes.len() && (0x20..=0x2f).contains(&bytes[scan]) {
                    scan += 1;
                }
                if bytes
                    .get(scan)
                    .is_some_and(|byte| (0x40..=0x7e).contains(byte))
                {
                    return Some(Matched {
                        start: cursor,
                        escape: Escape::Csi,
                        end: scan + 1,
                    });
                }
            }
            Some(b']') => {
                if let Some((stop, end)) = payload_end(bytes, cursor + 2) {
                    return Some(Matched {
                        start: cursor,
                        escape: Escape::Osc(&text[cursor + 2..stop]),
                        end,
                    });
                }
            }
            Some(b'_') => {
                if let Some((_, end)) = payload_end(bytes, cursor + 2) {
                    return Some(Matched {
                        start: cursor,
                        escape: Escape::Apc,
                        end,
                    });
                }
            }
            _ => {}
        }
        // Not a sequence after all: the original's alternation fails here and the engine retries one
        // character later, so a later escape in the same run is still found.
        cursor += 1;
    }
    None
}

/// Removes every recognised escape sequence, and the stray `ESC` bytes that are left.
#[must_use]
pub fn strip_ansi_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    while let Some(found) = next_escape(text, last) {
        out.push_str(&text[last..found.start].replace('\u{1b}', ""));
        last = found.end;
    }
    out.push_str(&text[last..].replace('\u{1b}', ""));
    out
}

/// Converts ANSI-escaped text to HTML with inline styles.
///
/// Spans nest inside links: a style change closes the open span, and the new one is opened inside
/// the link, which is why the link is tracked separately from the span.
#[must_use]
pub fn ansi_to_html(text: &str) -> String {
    let mut style = TextStyle::default();
    let mut result = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut in_span = false;
    let mut in_link = false;

    let close_span = |result: &mut String, in_span: &mut bool| {
        if *in_span {
            result.push_str("</span>");
            *in_span = false;
        }
    };
    let open_span = |result: &mut String, style: &TextStyle, in_span: &mut bool| {
        if style.has_style() {
            result.push_str("<span style=\"");
            result.push_str(&style.to_inline_css());
            result.push_str("\">");
            *in_span = true;
        }
    };

    while let Some(found) = next_escape(text, last) {
        let before = &text[last..found.start];
        if !before.is_empty() {
            result.push_str(&escape_html(&before.replace('\u{1b}', "")));
        }

        match found.escape {
            Escape::Sgr(param_text) => {
                close_span(&mut result, &mut in_span);
                apply_sgr_code(&sgr_params(param_text), &mut style);
                open_span(&mut result, &style, &mut in_span);
            }
            Escape::Osc(payload) => {
                if let Some(url) = osc8_url(payload) {
                    close_span(&mut result, &mut in_span);
                    if in_link {
                        result.push_str("</a>");
                        in_link = false;
                    }
                    if !url.is_empty() && is_safe_link(&url) {
                        result.push_str("<a href=\"");
                        result.push_str(&escape_html(&url));
                        result.push_str("\">");
                        in_link = true;
                    }
                    open_span(&mut result, &style, &mut in_span);
                }
            }
            // Other CSI, APC and non-hyperlink OSC sequences are dropped.
            Escape::Csi | Escape::Apc => {}
        }

        last = found.end;
    }

    let remaining = &text[last..];
    if !remaining.is_empty() {
        result.push_str(&escape_html(&remaining.replace('\u{1b}', "")));
    }

    close_span(&mut result, &mut in_span);
    if in_link {
        result.push_str("</a>");
    }
    result
}

/// Converts ANSI-escaped lines to HTML, one `div` each, an empty line becoming a non-breaking space.
#[must_use]
pub fn ansi_lines_to_html<S: AsRef<str>>(lines: &[S]) -> String {
    let mut out = String::new();
    for line in lines {
        let converted = ansi_to_html(line.as_ref());
        out.push_str("<div class=\"ansi-line\">");
        if converted.is_empty() {
            out.push_str("&nbsp;");
        } else {
            out.push_str(&converted);
        }
        out.push_str("</div>");
    }
    out
}

/// The URL of an OSC 8 hyperlink payload (`8;params;url`), with the control characters browsers
/// strip removed.
///
/// The URL is only offered to [`is_safe_link`] after trimming and dropping C0 controls, because a
/// browser would ignore those characters when resolving the scheme as well - so `java\tscript:`
/// must not pass the scheme check.
fn osc8_url(payload: &str) -> Option<String> {
    let rest = payload.strip_prefix("8;")?;
    let url = rest.split_once(';').map(|(_, url)| url)?;
    let cleaned: String = url
        .trim()
        .chars()
        .filter(|character| !matches!(character, '\u{00}'..='\u{1f}' | '\u{7f}'))
        .collect();
    Some(cleaned)
}

/// Whether a link target uses a scheme an exported transcript may carry.
fn is_safe_link(url: &str) -> bool {
    let lower = url.to_lowercase();
    lower.starts_with("https:") || lower.starts_with("http:") || lower.starts_with("mailto:")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_escaped_and_left_alone() {
        assert_eq!(
            ansi_to_html("a < b & \"c\""),
            "a &lt; b &amp; &quot;c&quot;"
        );
    }

    #[test]
    fn sgr_codes_become_one_span_per_run() {
        assert_eq!(
            ansi_to_html("\u{1b}[1;31mred\u{1b}[0m plain"),
            "<span style=\"color:#800000;font-weight:bold\">red</span> plain"
        );
    }

    #[test]
    fn non_sgr_sequences_are_dropped() {
        assert_eq!(ansi_to_html("a\u{1b}[2Kb\u{1b}]0;title\u{7}c"), "abc");
    }

    #[test]
    fn strip_leaves_no_escape_bytes() {
        assert_eq!(
            strip_ansi_escapes("\u{1b}[31mx\u{1b}\u{1b}]8;;http://a\u{7}"),
            "x"
        );
    }
}
