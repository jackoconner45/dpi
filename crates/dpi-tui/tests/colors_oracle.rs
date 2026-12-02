// Differential tests for the colour model against golden values from the original TypeScript.
//
// Each fixture is produced by tools/gen-golden.mjs, which runs the real implementation. A failure
// here means the port disagrees with the original, not that a hand-written expectation is stale.
//
// Two kinds of comparison, because two kinds of value reach different places:
//
//   * Exact for everything that reaches the terminal: the 256-entry palette, rounded 8-bit channels,
//     `#rrggbb` strings, SGR sequences, base64 payloads, MACs. These are the bytes the differential
//     renderer compares between frames.
//   * `CHANNEL_EPSILON` (1e-9) for raw Oklab/OKLCH/OKHSL channels. Rust's `f64` and V8's doubles
//     perform the same IEEE-754 operations, so all the arithmetic agrees exactly; only the last bits
//     of `sin`, `cos` and `cbrt` differ, because the two libms are different implementations. 1e-9
//     is far above that noise (a few ulps, ~1e-16 relative) and far below the 1/510 channel spacing
//     at which rounding could pick a different byte, so every rounded result is still compared
//     exactly rather than with the epsilon.

use dpi_tui::{
    BlockedKind, CHANNEL_EPSILON, Color, ColorMixSpace, OscColorTarget, ProgramResumeCommand,
    ProgramResumeSender, ProgramState, ProgramStatus, RgbColor, TerminalColorMode,
    TerminalColorScheme, TextAttributes, TextStyle, background_ansi, color_to_hex, color_to_okhsl,
    color_to_oklch, color_to_rgb, foreground_ansi, format_program_resume,
    format_program_resume_clear, format_program_status, indexed_color, is_program_status_reply,
    mix_colors, okhsl_color, oklch_color, parse_color, parse_osc_color_response,
    parse_terminal_color_scheme_report, rgb_color, style_text, style_text_with_ansi,
    take_program_resume_token,
};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
    let text = std::fs::read_to_string(format!("{path}{name}.json")).unwrap_or_else(|error| {
        panic!("read fixture {name}.json: {error}; run tools/gen-golden.mjs")
    });
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture {name}.json: {error}"))
}

/// The colour a JSON `{kind, ...}` object describes, or `Err` with the fixture's path on a shape
/// mismatch.
fn color_of(value: &Value) -> Result<Color, String> {
    match value["kind"].as_str() {
        Some("indexed") => Ok(Color::Indexed(byte(value, "index"))),
        Some("rgb") => Ok(Color::Rgb(RgbColor {
            r: number(value, "r"),
            g: number(value, "g"),
            b: number(value, "b"),
        })),
        Some("oklch") => Ok(Color::Oklch {
            l: number(value, "l"),
            c: number(value, "c"),
            h: number(value, "h"),
        }),
        other => Err(format!("unexpected colour kind {other:?} in {value}")),
    }
}

fn number(value: &Value, key: &str) -> f64 {
    value[key]
        .as_f64()
        .unwrap_or_else(|| panic!("{key} is not a number in {value}"))
}

fn byte(value: &Value, key: &str) -> u8 {
    value[key]
        .as_u64()
        .unwrap_or_else(|| panic!("{key} is not an integer in {value}")) as u8
}

fn text(value: &Value, key: &str) -> String {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is not a string in {value}"))
        .to_string()
}

/// Compare two channel values, allowing only the transcendental libm noise.
fn assert_close(actual: f64, expected: f64, what: &str, mismatches: &mut Vec<String>) {
    if actual.is_nan() && expected.is_nan() {
        return;
    }
    if (actual - expected).abs() > CHANNEL_EPSILON && mismatches.len() < 20 {
        mismatches.push(format!("{what}: expected {expected:?} got {actual:?}"));
    }
}

fn assert_exact<T: PartialEq + std::fmt::Debug>(
    actual: T,
    expected: T,
    what: &str,
    mismatches: &mut Vec<String>,
) {
    if actual != expected && mismatches.len() < 20 {
        mismatches.push(format!("{what}: expected {expected:?} got {actual:?}"));
    }
}

fn report(name: &str, mismatches: Vec<String>) {
    assert!(
        mismatches.is_empty(),
        "{} {name} mismatches:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// Every conversion the fixture records for one colour, compared exactly where the original's output
/// is exact and with the epsilon where it is a raw channel.
fn check_conversions(color: Color, expected: &Value, label: &str, mismatches: &mut Vec<String>) {
    let rgb = color_to_rgb(color);
    let expected_rgb = &expected["rgb"];
    assert_exact(
        (rgb.r, rgb.g, rgb.b),
        (
            number(expected_rgb, "r"),
            number(expected_rgb, "g"),
            number(expected_rgb, "b"),
        ),
        &format!("{label} rgb"),
        mismatches,
    );
    assert_exact(
        color_to_hex(color),
        text(expected, "hex"),
        &format!("{label} hex"),
        mismatches,
    );

    let oklch = color_to_oklch(color);
    let expected_oklch = &expected["oklch"];
    assert_close(
        oklch.l,
        number(expected_oklch, "l"),
        &format!("{label} oklch.l"),
        mismatches,
    );
    // Both sides must agree on whether the colour is achromatic, not on the exact dust value.
    let expected_c = number(expected_oklch, "c");
    if oklch.c >= CHANNEL_EPSILON || expected_c >= CHANNEL_EPSILON {
        assert_close(oklch.c, expected_c, &format!("{label} oklch.c"), mismatches);
    }
    // A gray has no hue: `atan2` of two components that are both floating-point dust returns
    // whichever of 0/180/±dust the last bits happen to give, and a different libm flips the sign of
    // that dust. The hue is therefore only compared when the chroma is not dust; `mix_colors` uses
    // the same 1e-9 threshold to decide a colour is gray and borrow the other one's hue.
    if oklch.c >= CHANNEL_EPSILON || expected_c >= CHANNEL_EPSILON {
        assert_close(
            oklch.h,
            number(expected_oklch, "h"),
            &format!("{label} oklch.h"),
            mismatches,
        );
    }

    let okhsl = color_to_okhsl(color);
    let expected_okhsl = &expected["okhsl"];
    assert_close(
        okhsl.h,
        number(expected_okhsl, "h"),
        &format!("{label} okhsl.h"),
        mismatches,
    );
    assert_close(
        okhsl.s,
        number(expected_okhsl, "s"),
        &format!("{label} okhsl.s"),
        mismatches,
    );
    assert_close(
        okhsl.l,
        number(expected_okhsl, "l"),
        &format!("{label} okhsl.l"),
        mismatches,
    );

    assert_exact(
        foreground_ansi(color, TerminalColorMode::Palette256),
        text(expected, "fg256"),
        &format!("{label} fg 256"),
        mismatches,
    );
    assert_exact(
        foreground_ansi(color, TerminalColorMode::Truecolor),
        text(expected, "fgTrue"),
        &format!("{label} fg truecolor"),
        mismatches,
    );
    assert_exact(
        background_ansi(color, TerminalColorMode::Palette256),
        text(expected, "bg256"),
        &format!("{label} bg 256"),
        mismatches,
    );
    assert_exact(
        background_ansi(color, TerminalColorMode::Truecolor),
        text(expected, "bgTrue"),
        &format!("{label} bg truecolor"),
        mismatches,
    );
}

/// All 256 indexed colours through every conversion.
#[test]
fn indexed_colours_match_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["indexed"].as_array().expect("indexed array") {
        let index = byte(case, "index");
        let color = indexed_color(index as f64).expect("valid index");
        check_conversions(color, case, &format!("index {index}"), &mut mismatches);
    }
    report("indexed", mismatches);
}

/// A coarse grid of sRGB triples plus random ones.
#[test]
fn rgb_colours_match_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["rgb"].as_array().expect("rgb array") {
        let channels = &case["rgb"];
        let color = rgb_color(
            number(channels, "r"),
            number(channels, "g"),
            number(channels, "b"),
        )
        .expect("valid channels");
        check_conversions(color, case, "rgb", &mut mismatches);
    }
    report("rgb", mismatches);
}

/// An OKLCH grid including out-of-gamut chroma, plus random values.
#[test]
fn oklch_colours_match_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["oklch"].as_array().expect("oklch array") {
        let color = oklch_color(number(case, "l"), number(case, "c"), number(case, "h"))
            .expect("valid channels");
        check_conversions(color, case, "oklch", &mut mismatches);
    }
    report("oklch", mismatches);
}

/// OKHSL conversions straight to sRGB.
#[test]
fn okhsl_colours_match_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["okhsl"].as_array().expect("okhsl array") {
        let color = okhsl_color(number(case, "h"), number(case, "s"), number(case, "l"))
            .expect("valid channels");
        let rgb = color_to_rgb(color);
        let expected = &case["rgb"];
        assert_exact(
            (rgb.r, rgb.g, rgb.b),
            (
                number(expected, "r"),
                number(expected, "g"),
                number(expected, "b"),
            ),
            &format!(
                "okhsl({}, {}, {}) rgb",
                number(case, "h"),
                number(case, "s"),
                number(case, "l")
            ),
            &mut mismatches,
        );
        assert_exact(
            color_to_hex(color),
            text(case, "hex"),
            &format!("okhsl({}) hex", number(case, "h")),
            &mut mismatches,
        );
    }
    report("okhsl", mismatches);
}

/// Constructor validation: the same arguments must be accepted and rejected.
#[test]
fn constructor_validation_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["constructors"].as_array().expect("constructors array") {
        let name = text(case, "name");
        let args: Vec<f64> = case["args"]
            .as_array()
            .expect("args array")
            .iter()
            .map(|argument| {
                // JSON cannot carry NaN or Infinity, so the fixture records those by name.
                match argument {
                    Value::Number(number) => number.as_f64().expect("number"),
                    Value::String(special) => match special.as_str() {
                        "NaN" => f64::NAN,
                        "Infinity" => f64::INFINITY,
                        "-Infinity" => f64::NEG_INFINITY,
                        other => other.parse().unwrap_or_else(|_| panic!("argument {other}")),
                    },
                    other => panic!("argument {other} is not a number"),
                }
            })
            .collect();
        let result = match name.as_str() {
            "indexed" => indexed_color(args[0]),
            "rgb" => rgb_color(args[0], args[1], args[2]),
            "oklch" => oklch_color(args[0], args[1], args[2]),
            "okhsl" => okhsl_color(args[0], args[1], args[2]),
            other => panic!("unknown constructor {other}"),
        };
        let accepted = case["ok"].as_bool().expect("ok flag");
        assert_exact(
            result.is_ok(),
            accepted,
            &format!("{name}({args:?}) accepted"),
            &mut mismatches,
        );
        if let (Ok(actual), true) = (result, accepted) {
            let expected = color_of(&case["value"]).expect("expected colour");
            match (actual, expected) {
                (Color::Indexed(a), Color::Indexed(b)) => {
                    assert_exact(a, b, &format!("{name} index"), &mut mismatches)
                }
                (
                    Color::Oklch { l, c, h },
                    Color::Oklch {
                        l: el,
                        c: ec,
                        h: eh,
                    },
                ) => {
                    assert_close(l, el, &format!("{name} l"), &mut mismatches);
                    assert_close(c, ec, &format!("{name} c"), &mut mismatches);
                    assert_close(h, eh, &format!("{name} h"), &mut mismatches);
                }
                (actual, expected) => {
                    let actual = color_to_rgb(actual);
                    let expected = color_to_rgb(expected);
                    assert_exact(
                        (actual.r, actual.g, actual.b),
                        (expected.r, expected.g, expected.b),
                        &format!("{name} rgb"),
                        &mut mismatches,
                    );
                }
            }
        }
    }
    report("constructors", mismatches);
}

/// `parseColor`: hex, OKLCH, OKHSL, and everything the patterns reject.
#[test]
fn parse_color_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["parse"].as_array().expect("parse array") {
        let input = text(case, "input");
        check_parse(parse_color(&input), case, &input, &mut mismatches);
    }
    report("parse", mismatches);
}

/// `parseColor(number)`: only integers 0-255 pass.
#[test]
fn parse_color_index_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["parseNumbers"].as_array().expect("parseNumbers array") {
        let input = text(case, "input");
        let index: f64 = match input.as_str() {
            "NaN" => f64::NAN,
            "Infinity" => f64::INFINITY,
            "-Infinity" => f64::NEG_INFINITY,
            other => other.parse().unwrap_or_else(|_| panic!("number {other}")),
        };
        check_parse(
            dpi_tui::parse_color_index(index),
            case,
            &input,
            &mut mismatches,
        );
    }
    report("parseNumbers", mismatches);
}

fn check_parse(
    result: Result<Color, String>,
    case: &Value,
    label: &str,
    mismatches: &mut Vec<String>,
) {
    let accepted = case["ok"].as_bool().expect("ok flag");
    assert_exact(
        result.is_ok(),
        accepted,
        &format!("parse {label:?} accepted"),
        mismatches,
    );
    if let (Ok(actual), true) = (result, accepted) {
        let expected = color_of(&case["value"]).expect("expected colour");
        match (actual, expected) {
            (
                Color::Oklch { l, c, h },
                Color::Oklch {
                    l: el,
                    c: ec,
                    h: eh,
                },
            ) => {
                assert_close(l, el, &format!("{label} l"), mismatches);
                assert_close(c, ec, &format!("{label} c"), mismatches);
                assert_close(h, eh, &format!("{label} h"), mismatches);
            }
            (actual, expected) => {
                // A palette index is exact; sRGB channels are exact apart from `okhsl`, which goes
                // through the transcendental path.
                match (actual, expected) {
                    (Color::Indexed(a), _) => assert_exact(
                        a as f64,
                        number(&case["value"], "index"),
                        &format!("{label} index"),
                        mismatches,
                    ),
                    (actual, expected) => {
                        let actual = color_to_rgb(actual);
                        let expected = color_to_rgb(expected);
                        assert_exact(
                            (actual.r, actual.g, actual.b),
                            (expected.r, expected.g, expected.b),
                            &format!("{label} rgb"),
                            mismatches,
                        );
                    }
                }
            }
        }
    }
}

fn attributes_of(value: &Value) -> TextAttributes {
    let flag = |key: &str| value[key].as_bool().unwrap_or(false);
    TextAttributes {
        bold: flag("bold"),
        dim: flag("dim"),
        italic: flag("italic"),
        underline: flag("underline"),
        inverse: flag("inverse"),
        strikethrough: flag("strikethrough"),
    }
}

/// A `TextStyle` from a fixture `options` object, whose colours are `null` when absent.
fn style_of(value: &Value) -> TextStyle {
    let optional_color = |key: &str| {
        if value[key].is_null() {
            None
        } else {
            Some(color_of(&value[key]).expect("colour"))
        }
    };
    TextStyle {
        attributes: attributes_of(value),
        fg: optional_color("fg"),
        bg: optional_color("bg"),
    }
}

fn mode_of(value: &Value) -> TerminalColorMode {
    match value.as_str().expect("mode string") {
        "256color" => TerminalColorMode::Palette256,
        "truecolor" => TerminalColorMode::Truecolor,
        other => panic!("unknown mode {other}"),
    }
}

/// `styleText` over every attribute combination and a colour sweep, both terminal modes.
#[test]
fn style_text_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["styles"].as_array().expect("styles array") {
        let content = text(case, "text");
        let mode = mode_of(&case["mode"]);
        let style = style_of(&case["options"]);
        assert_exact(
            style_text(&content, &style, mode),
            text_(case),
            &format!("styleText({content:?}, {})", text(case, "mode")),
            &mut mismatches,
        );
    }
    report("styles", mismatches);
}

/// The fixture key is `out`; named so the failure report does not shadow the text variable.
fn text_(case: &Value) -> String {
    text(case, "out")
}

/// `styleTextWithAnsi` with precomputed, possibly empty, escape sequences.
#[test]
fn style_text_with_ansi_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["styleWithAnsi"]
        .as_array()
        .expect("styleWithAnsi array")
    {
        let fg = case["fg"].as_str();
        let bg = case["bg"].as_str();
        assert_exact(
            style_text_with_ansi("styled", fg, bg, &attributes_of(&case["options"])),
            text_(case),
            &format!("styleTextWithAnsi({fg:?}, {bg:?})"),
            &mut mismatches,
        );
    }
    report("styleWithAnsi", mismatches);
}

/// `mixColors` in both spaces, including the amount validation.
#[test]
fn mix_colors_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["mixes"].as_array().expect("mixes array") {
        let first = color_of(&case["first"]).expect("first");
        let second = color_of(&case["second"]).expect("second");
        let space = match case["space"].as_str().expect("space") {
            "oklch" => ColorMixSpace::Oklch,
            "srgb" => ColorMixSpace::Srgb,
            other => panic!("unknown space {other}"),
        };
        let amount = match &case["amount"] {
            Value::Number(number) => number.as_f64().expect("amount"),
            Value::String(special) => match special.as_str() {
                "NaN" => f64::NAN,
                "Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                other => other.parse().unwrap_or_else(|_| panic!("amount {other}")),
            },
            other => panic!("unexpected amount {other}"),
        };
        let result = mix_colors(first, second, amount, space);
        let accepted = case.get("out").is_some();
        assert_exact(
            result.is_ok(),
            accepted,
            &format!("mix amount {amount} accepted"),
            &mut mismatches,
        );
        let Ok(actual) = result else { continue };

        let expected = color_of(&case["out"]).expect("mixed colour");
        match (actual, expected) {
            (
                Color::Oklch { l, c, h },
                Color::Oklch {
                    l: el,
                    c: ec,
                    h: eh,
                },
            ) => {
                assert_close(l, el, "mix l", &mut mismatches);
                assert_close(c, ec, "mix c", &mut mismatches);
                assert_close(h, eh, "mix h", &mut mismatches);
            }
            (actual, expected) => {
                let actual = color_to_rgb(actual);
                let expected = color_to_rgb(expected);
                // Only an indexed or plain sRGB input keeps sRGB mixing pure arithmetic. An OKLCH
                // input reaches the mix through `colorToRgb`, i.e. through `sin`/`cos`, so those
                // cases carry the libm noise and take the epsilon. Either way the rounded bytes -
                // the hex string below and every SGR sequence - are compared exactly.
                if space == ColorMixSpace::Srgb
                    && matches!(first, Color::Indexed(_) | Color::Rgb(_))
                    && matches!(second, Color::Indexed(_) | Color::Rgb(_))
                {
                    assert_exact(
                        (actual.r, actual.g, actual.b),
                        (expected.r, expected.g, expected.b),
                        "mix srgb channels",
                        &mut mismatches,
                    );
                } else {
                    assert_close(actual.r, expected.r, "mix r", &mut mismatches);
                    assert_close(actual.g, expected.g, "mix g", &mut mismatches);
                    assert_close(actual.b, expected.b, "mix b", &mut mismatches);
                }
            }
        }
        assert_exact(
            color_to_hex(actual),
            text(case, "hex"),
            "mix hex",
            &mut mismatches,
        );
        // The fixture's separate `rgb` field is the same value the channel block above compares, so
        // it only needs to agree with `colorToRgb` of the mixed colour, not repeat the comparison.
        let expected_rgb = &case["rgb"];
        let mixed = color_to_rgb(actual);
        assert_close(
            mixed.r,
            number(expected_rgb, "r"),
            "mix rgb r",
            &mut mismatches,
        );
        assert_close(
            mixed.g,
            number(expected_rgb, "g"),
            "mix rgb g",
            &mut mismatches,
        );
        assert_close(
            mixed.b,
            number(expected_rgb, "b"),
            "mix rgb b",
            &mut mismatches,
        );
    }
    report("mixes", mismatches);
}

/// OSC 997 color-scheme reports, repeated and malformed.
#[test]
fn color_scheme_report_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["schemes"].as_array().expect("schemes array") {
        let input = text(case, "input");
        let expected = match case["scheme"].as_str() {
            Some("dark") => Some(TerminalColorScheme::Dark),
            Some("light") => Some(TerminalColorScheme::Light),
            None => None,
            other => panic!("unknown scheme {other:?}"),
        };
        assert_exact(
            parse_terminal_color_scheme_report(&input),
            expected,
            &format!("scheme report {input:?}"),
            &mut mismatches,
        );
    }
    report("schemes", mismatches);
}

/// OSC 10/11/4 color replies in every encoding terminals emit.
#[test]
fn osc_color_response_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["oscReplies"].as_array().expect("oscReplies array") {
        let input = text(case, "input");
        let response = parse_osc_color_response(&input);
        let expected_target = &case["target"];
        match expected_target {
            Value::Null => assert_exact(
                response.is_none(),
                true,
                &format!("osc {input:?} not a reply"),
                &mut mismatches,
            ),
            Value::String(target) => {
                let expected = match target.as_str() {
                    "foreground" => OscColorTarget::Foreground,
                    "background" => OscColorTarget::Background,
                    other => panic!("unknown target {other}"),
                };
                assert_exact(
                    response.map(|response| response.target),
                    Some(expected),
                    &format!("osc {input:?} target"),
                    &mut mismatches,
                );
            }
            Value::Number(index) => assert_exact(
                response.map(|response| response.target),
                Some(OscColorTarget::Palette(
                    index.as_u64().expect("index") as u16
                )),
                &format!("osc {input:?} palette index"),
                &mut mismatches,
            ),
            other => panic!("unexpected target {other}"),
        }

        let expected_rgb = &case["rgb"];
        let actual_rgb = response.and_then(|response| response.rgb);
        match (actual_rgb, expected_rgb) {
            (Some(actual), Value::Object(_)) => assert_exact(
                (actual.r, actual.g, actual.b),
                (
                    number(expected_rgb, "r"),
                    number(expected_rgb, "g"),
                    number(expected_rgb, "b"),
                ),
                &format!("osc {input:?} rgb"),
                &mut mismatches,
            ),
            (None, Value::Null) => {}
            (actual, expected) => mismatches.push(format!(
                "osc {input:?}: expected rgb {expected}, got {actual:?}"
            )),
        }
    }
    report("oscReplies", mismatches);
}

fn blocked_kind(name: &str) -> BlockedKind {
    match name {
        "permission" => BlockedKind::Permission,
        "question" => BlockedKind::Question,
        "auth" => BlockedKind::Auth,
        other => panic!("unknown blocked kind {other}"),
    }
}

fn program_status_of(value: &Value) -> ProgramStatus {
    let state = match value["state"].as_str().expect("state") {
        "idle" => ProgramState::Idle,
        "working" => ProgramState::Working,
        "blocked" => ProgramState::Blocked(value["kind"].as_str().map(blocked_kind)),
        "done" => ProgramState::Done,
        "error" => ProgramState::Error,
        "clear" => ProgramState::Clear,
        other => panic!("unknown state {other}"),
    };
    ProgramStatus {
        state,
        app: value["app"].as_str().map(str::to_string),
        message: value["message"].as_str().map(str::to_string),
    }
}

/// Status reports: every state, app validation, control characters, and the message limit.
#[test]
fn program_status_format_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["programStatus"]
        .as_array()
        .expect("programStatus array")
    {
        let status = program_status_of(&case["status"]);
        assert_exact(
            format_program_status(&status),
            text(case, "out"),
            &format!("formatProgramStatus({})", case["status"]),
            &mut mismatches,
        );
    }
    report("programStatus", mismatches);
}

/// The OSC 7501 reply format, including later spec pairs.
#[test]
fn program_status_reply_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["statusReplies"]
        .as_array()
        .expect("statusReplies array")
    {
        let input = text(case, "input");
        assert_exact(
            is_program_status_reply(&input),
            case["reply"].as_bool().expect("reply flag"),
            &format!("isProgramStatusReply({input:?})"),
            &mut mismatches,
        );
    }
    report("statusReplies", mismatches);
}

/// Resume reports: reportable and non-reportable commands, both directions of the limit.
#[test]
fn program_resume_format_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    let sender = ProgramResumeSender {
        token: "token-1".to_string(),
        pid: 4242.0,
        time: 1_700_000_000.0,
    };
    for case in data["resumeCommands"]
        .as_array()
        .expect("resumeCommands array")
    {
        let argv = case["argv"]
            .as_array()
            .expect("argv array")
            .iter()
            .map(|argument| argument.as_str().expect("argument").to_string())
            .collect();
        let command = ProgramResumeCommand {
            argv,
            cwd: case["cwd"].as_str().map(str::to_string),
        };
        assert_exact(
            format_program_resume(&command, &sender),
            case["out"].as_str().map(str::to_string),
            &format!("formatProgramResume({command:?})"),
            &mut mismatches,
        );
    }
    report("resumeCommands", mismatches);

    let mut mismatches = Vec::new();
    for case in data["resumeClear"].as_array().expect("resumeClear array") {
        let sender = sender_of(&case["sender"]);
        assert_exact(
            format_program_resume_clear(&sender),
            text(case, "out"),
            "formatProgramResumeClear",
            &mut mismatches,
        );
    }
    report("resumeClear", mismatches);
}

fn sender_of(value: &Value) -> ProgramResumeSender {
    ProgramResumeSender {
        token: text(value, "token"),
        pid: number(value, "pid"),
        time: number(value, "time"),
    }
}

/// `takeProgramResumeToken` removes the variable and treats an empty value as absent.
#[test]
fn program_resume_token_matches_the_oracle() {
    let data = fixture("colors");
    let mut mismatches = Vec::new();
    for case in data["resumeTokens"].as_array().expect("resumeTokens array") {
        let mut env: Vec<(String, String)> = case["env"]
            .as_object()
            .expect("env object")
            .iter()
            .map(|(name, value)| (name.clone(), value.as_str().expect("value").to_string()))
            .collect();
        let token = take_program_resume_token(&mut env);
        assert_exact(
            token,
            case["token"].as_str().map(str::to_string),
            &format!("takeProgramResumeToken({})", case["env"]),
            &mut mismatches,
        );
        let expected: Vec<(String, String)> = case["remaining"]
            .as_object()
            .expect("remaining object")
            .iter()
            .map(|(name, value)| (name.clone(), value.as_str().expect("value").to_string()))
            .collect();
        let mut actual = env.clone();
        let mut expected_sorted = expected;
        actual.sort();
        expected_sorted.sort();
        assert_exact(
            actual,
            expected_sorted,
            &format!("takeProgramResumeToken({}) remaining", case["env"]),
            &mut mismatches,
        );
    }
    report("resumeTokens", mismatches);
}
