// Differential tests for the markdown and image components against the original library.
//
// Every expectation in `fixtures/markdown_render.json` was produced by the real components in
// packages/tui/src (see tools/suites/markdown_render.mjs), including the SGR styling: the painters
// below build the same sequences the suite passes as theme functions, so byte equality here means
// the port renders identically to the original.

use dpi_tui::component::Component;
use dpi_tui::components::basic::Styler;
use dpi_tui::components::image::{Image, ImageDimensions, ImageOptions, ImageTheme};
use dpi_tui::components::markdown::{DefaultTextStyle, Markdown, MarkdownOptions, MarkdownTheme};
use serde_json::Value;
use std::rc::Rc;

fn fixture() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/markdown_render.json"
    );
    let text = std::fs::read_to_string(path).expect("read markdown_render.json");
    serde_json::from_str(&text).expect("parse markdown_render.json")
}

/// `\x1b[<open>m<text>\x1b[<close>m`, the suite's `paint`.
fn paint(open: &'static str, close: &'static str) -> Styler {
    Rc::new(move |text: &str| format!("\x1b[{open}m{text}\x1b[{close}m"))
}

/// The theme the suite passes to every component.
fn theme() -> MarkdownTheme {
    MarkdownTheme {
        heading: paint("1", "22"),
        link: paint("36", "39"),
        link_url: paint("90", "39"),
        code: paint("33", "39"),
        code_block: paint("32", "39"),
        code_block_border: paint("90", "39"),
        quote: paint("35", "39"),
        quote_border: paint("90", "39"),
        hr: paint("90", "39"),
        list_bullet: paint("36", "39"),
        bold: paint("1", "22"),
        italic: paint("3", "23"),
        strikethrough: paint("9", "29"),
        underline: paint("4", "24"),
        highlight_code: None,
        code_block_indent: None,
    }
}

fn options() -> MarkdownOptions {
    MarkdownOptions::default()
}

fn widths(case: &Value) -> Vec<usize> {
    case["widths"]
        .as_array()
        .expect("widths")
        .iter()
        .map(|width| width.as_u64().expect("width") as usize)
        .collect()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("array")
        .iter()
        .map(|item| item.as_str().expect("string").to_string())
        .collect()
}

fn renders(case: &Value) -> Vec<Vec<String>> {
    case["renders"]
        .as_array()
        .expect("renders")
        .iter()
        .map(strings)
        .collect()
}

/// Compare expected renders with actual ones, recording the first differing line of each.
fn compare(
    component: &str,
    label: &str,
    expected: &[Vec<String>],
    actual: &[Vec<String>],
    mismatches: &mut Vec<String>,
) {
    if expected.len() != actual.len() {
        mismatches.push(format!(
            "{component}[{label}]: expected {} renders, got {}",
            expected.len(),
            actual.len()
        ));
        return;
    }
    for (index, (expected_lines, actual_lines)) in expected.iter().zip(actual.iter()).enumerate() {
        if expected_lines == actual_lines {
            continue;
        }
        let width = index;
        let first = expected_lines
            .iter()
            .zip(actual_lines)
            .position(|(expected, actual)| expected != actual);
        let detail = match first {
            Some(line) => format!(
                "line {line}:\n  expected {:?}\n  actual   {:?}",
                expected_lines[line], actual_lines[line]
            ),
            None => format!(
                "{} lines vs {} lines",
                expected_lines.len(),
                actual_lines.len()
            ),
        };
        mismatches.push(format!("{component}[{label}] width #{width}: {detail}"));
    }
}

#[test]
fn markdown_documents_match_oracle() {
    let data = fixture();
    let cases = data["documents"].as_array().expect("documents");
    let mut mismatches = Vec::new();

    for case in cases {
        let source = case["source"].as_str().expect("source");
        let name = case["name"].as_str().expect("name");
        let markdown = Markdown::new(source, 0, 0, theme(), None, options());
        let actual: Vec<Vec<String>> = widths(case)
            .into_iter()
            .map(|width| markdown.render(width))
            .collect();
        compare("markdown", name, &renders(case), &actual, &mut mismatches);
    }

    assert!(
        mismatches.is_empty(),
        "markdown: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn markdown_padding_matches_oracle() {
    let data = fixture();
    let case = &data["padded"];
    let source = case["source"].as_str().expect("source");
    let padding_x = case["paddingX"].as_u64().expect("paddingX") as usize;
    let padding_y = case["paddingY"].as_u64().expect("paddingY") as usize;
    let markdown = Markdown::new(source, padding_x, padding_y, theme(), None, options());
    let actual: Vec<Vec<String>> = widths(case)
        .into_iter()
        .map(|width| markdown.render(width))
        .collect();
    let mut mismatches = Vec::new();
    compare(
        "markdown",
        "padded",
        &renders(case),
        &actual,
        &mut mismatches,
    );
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn markdown_background_matches_oracle() {
    let data = fixture();
    let case = &data["backgrounded"];
    let source = case["source"].as_str().expect("source");
    let background = DefaultTextStyle {
        bg_color: Some(paint("48", "49")),
        ..DefaultTextStyle::default()
    };
    let markdown = Markdown::new(source, 1, 1, theme(), Some(background), options());
    let actual: Vec<Vec<String>> = widths(case)
        .into_iter()
        .map(|width| markdown.render(width))
        .collect();
    let mut mismatches = Vec::new();
    compare(
        "markdown",
        "backgrounded",
        &renders(case),
        &actual,
        &mut mismatches,
    );
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn markdown_default_style_matches_oracle() {
    let data = fixture();
    let case = &data["defaultStyled"];
    let source = case["source"].as_str().expect("source");
    let style = DefaultTextStyle {
        color: Some(paint("37", "39")),
        bg_color: None,
        bold: true,
        italic: true,
        strikethrough: true,
        underline: true,
    };
    let markdown = Markdown::new(source, 0, 0, theme(), Some(style), options());
    let actual: Vec<Vec<String>> = widths(case)
        .into_iter()
        .map(|width| markdown.render(width))
        .collect();
    let mut mismatches = Vec::new();
    compare(
        "markdown",
        "defaultStyled",
        &renders(case),
        &actual,
        &mut mismatches,
    );
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// Streaming text through one component must render exactly what a fresh component renders.
#[test]
fn markdown_streaming_matches_fresh_render() {
    let data = fixture();
    let cases = data["streaming"].as_array().expect("streaming");
    let mut mismatches = Vec::new();
    let mut streamed = Markdown::new("", 0, 0, theme(), None, options());

    for case in cases {
        let text = case["text"].as_str().expect("text");
        streamed.set_text(text);
        let actual = streamed.render(40);
        let expected = strings(&case["actual"]);
        if actual != expected {
            mismatches.push(format!(
                "{text:?}: differs from the original's streamed render"
            ));
            continue;
        }
        // The fresh render is the fixture's own check that block reuse does not change the output.
        let fresh = Markdown::new(text, 0, 0, theme(), None, options()).render(40);
        if fresh != strings(&case["fresh"]) {
            mismatches.push(format!(
                "{text:?}: differs from the original's fresh render"
            ));
        }
        if fresh != actual {
            mismatches.push(format!("{text:?}: reused blocks changed the render"));
        }
    }

    assert!(
        mismatches.is_empty(),
        "streaming: {} of {} steps differ:\n{}",
        mismatches.len().min(20),
        cases.len(),
        mismatches
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// The option variants, the highlighted-code path and the OSC 8 link path, one test each.
#[test]
fn markdown_option_variants_match_oracle() {
    let data = fixture();
    let cases = data["variants"].as_array().expect("variants");
    let mut mismatches = Vec::new();

    for case in cases {
        let name = case["name"].as_str().expect("name");
        let source = case["source"].as_str().expect("source");
        let mut markdown_options = options();
        match name {
            "preserveOrderedListMarkers" => markdown_options.preserve_ordered_list_markers = true,
            "preserveBackslashEscapes" => markdown_options.preserve_backslash_escapes = true,
            "renderLatexOff" => markdown_options.render_latex = false,
            "transform" => {
                markdown_options.transform = Some(Rc::new(|markdown: &str, available: usize| {
                    format!(
                        "[{available}] {}",
                        markdown.replace("replace", "transformed")
                    )
                }))
            }
            other => panic!("unknown variant {other}"),
        }
        let markdown = Markdown::new(source, 0, 0, theme(), None, markdown_options);
        let actual: Vec<Vec<String>> = widths(case)
            .into_iter()
            .map(|width| markdown.render(width))
            .collect();
        compare("markdown", name, &renders(case), &actual, &mut mismatches);
    }

    assert!(
        mismatches.is_empty(),
        "variants: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn markdown_highlighted_code_matches_oracle() {
    let data = fixture();
    let case = &data["highlighted"];
    let source = case["source"].as_str().expect("source");

    let mut theme = theme();
    theme.code_block_indent = Some("\t".to_string());
    theme.highlight_code = Some(Rc::new(|code: &str, lang: Option<&str>| {
        code.split('\n')
            .enumerate()
            .map(|(index, line)| format!("\x1b[7m{}:{index}:{line}\x1b[27m", lang.unwrap_or("")))
            .collect()
    }));
    let markdown = Markdown::new(source, 0, 0, theme, None, options());
    let actual: Vec<Vec<String>> = widths(case)
        .into_iter()
        .map(|width| markdown.render(width))
        .collect();
    let mut mismatches = Vec::new();
    compare(
        "markdown",
        "highlighted",
        &renders(case),
        &actual,
        &mut mismatches,
    );
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// OSC 8 links are the one branch the default capability state does not reach. A terminal that
/// reports hyperlinks wraps the styled text in the sequence instead of printing the URL.
#[test]
fn markdown_hyperlinks_match_oracle() {
    use dpi_tui::terminal_image::{ImageProtocol, TerminalCapabilities, set_capabilities};

    let data = fixture();
    let case = &data["hyperlinked"];
    let source = case["source"].as_str().expect("source");
    set_capabilities(TerminalCapabilities {
        images: None::<ImageProtocol>,
        true_color: false,
        hyperlinks: true,
    });
    let markdown = Markdown::new(source, 0, 0, theme(), None, options());
    let actual: Vec<Vec<String>> = width_renders(case, &markdown);
    set_capabilities(TerminalCapabilities::default());

    let mut mismatches = Vec::new();
    compare(
        "markdown",
        "hyperlinked",
        &renders(case),
        &actual,
        &mut mismatches,
    );
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn width_renders(case: &Value, markdown: &Markdown) -> Vec<Vec<String>> {
    widths(case)
        .into_iter()
        .map(|width| markdown.render(width))
        .collect()
}

#[test]
fn image_fallback_matches_oracle() {
    let data = fixture();
    let cases = data["images"].as_array().expect("images");
    let mut mismatches = Vec::new();

    for case in cases {
        let mime_type = case["mimeType"].as_str().expect("mimeType");
        let options_value = &case["options"];
        let image_options = ImageOptions {
            max_width_cells: None,
            max_height_cells: None,
            filename: options_value["filename"].as_str().map(str::to_string),
            image_id: None,
        };
        let dimensions = case["dimensions"].as_object().map(|_| ImageDimensions {
            width_px: case["dimensions"]["widthPx"].as_u64().expect("widthPx"),
            height_px: case["dimensions"]["heightPx"].as_u64().expect("heightPx"),
        });
        let image = Image::new(
            "AAAA",
            mime_type,
            ImageTheme {
                fallback_color: paint("90", "39"),
            },
            image_options,
            dimensions,
        );
        let actual: Vec<Vec<String>> = widths(case)
            .into_iter()
            .map(|width| image.render(width))
            .collect();
        compare("image", mime_type, &renders(case), &actual, &mut mismatches);
    }

    assert!(
        mismatches.is_empty(),
        "image: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

/// A valid 4x3 PNG, the payload the protocol cases draw.
const PNG_4X3: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAQAAAADCAIAAAA7ljmRAAAADElEQVR4nGNgIAoAAAAnAAHKRxGqAAAAAElFTkSuQmCC";

/// The Kitty and iTerm2 paths: a terminal that speaks a protocol gets the encoded sequence and the
/// blank rows the TUI counts, instead of the fallback line.
#[test]
fn image_protocol_matches_oracle() {
    use dpi_tui::terminal_image::{
        CellSize, ImageProtocol, TerminalCapabilities, set_capabilities, set_cell_dimensions,
    };

    // The suite reads the default cell size the original starts with.
    set_cell_dimensions(CellSize {
        width_px: 9,
        height_px: 18,
    });

    let data = fixture();
    let cases = data["protocolImages"].as_array().expect("protocolImages");
    let mut mismatches = Vec::new();

    for (index, case) in cases.iter().enumerate() {
        let protocol = match case["protocol"].as_str().expect("protocol") {
            "kitty" => ImageProtocol::Kitty,
            "iterm2" => ImageProtocol::Iterm2,
            other => panic!("unknown protocol {other}"),
        };
        set_capabilities(TerminalCapabilities {
            images: Some(protocol),
            true_color: false,
            hyperlinks: false,
        });

        let options_value = &case["options"];
        let image_options = ImageOptions {
            max_width_cells: options_value["maxWidthCells"]
                .as_u64()
                .map(|cells| cells as usize),
            max_height_cells: options_value["maxHeightCells"]
                .as_u64()
                .map(|cells| cells as usize),
            filename: None,
            image_id: options_value["imageId"].as_u64(),
        };
        let image = Image::new(
            PNG_4X3,
            "image/png",
            ImageTheme {
                fallback_color: paint("90", "39"),
            },
            image_options,
            // Left to the payload header, which is what the original reads.
            None,
        );
        let actual: Vec<Vec<String>> = widths(case)
            .into_iter()
            .map(|width| image.render(width))
            .collect();
        compare(
            "image",
            &format!("{index}:{}", case["protocol"].as_str().expect("protocol")),
            &renders(case),
            &actual,
            &mut mismatches,
        );
    }
    set_capabilities(TerminalCapabilities::default());

    assert!(
        mismatches.is_empty(),
        "image protocol: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}
