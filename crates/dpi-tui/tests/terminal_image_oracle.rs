// Differential tests for the terminal-image module against golden values from the original
// TypeScript.
//
// Each fixture is produced by tools/gen-golden.mjs, which runs the real implementation. A failure
// here means the port disagrees with the original, not that a hand-written expectation is stale.
//
// Three kinds of case, because the module has three kinds of state:
//
//   * Pure functions: cell sizing, both encoders, the format header parsers. Compared exactly.
//   * Registry-backed image-line helpers: the fixture registers a fixed set of images, and the lines
//     it records carry only `i=<id>`. The tests register the same set in the same order; the
//     registry is thread-local, so a test never sees another test's images.
//   * Capability detection: a matrix of whole environments, each recorded for `linux` and `win32`
//     because the original branches on `process.platform`. Every case is replayed through an
//     environment lookup, so no test mutates the process environment.
//
// One value cannot cross JSON as-is: the original reports `Infinity` for an iTerm2 width it cannot
// read, so the fixture records `null` there, which is the port's `None` for the same thing.

use dpi_tui::{
    CellSize, ImageCellSize, ImageDimensions, ImageProtocol, ImageRenderOptions, Iterm2Dimension,
    Iterm2EncodeOptions, KittyEncodeOptions, KittyImageMetadata, TerminalCapabilities,
    calculate_image_cell_size, calculate_image_rows, crop_kitty_image_line, detect_capabilities,
    encode_iterm2, encode_kitty, get_gif_dimensions, get_image_line_extent, get_jpeg_dimensions,
    get_kitty_image_placement, get_png_dimensions, get_webp_dimensions, image_fallback,
    is_image_line, register_kitty_image_metadata, render_image, set_capabilities,
    set_cell_dimensions, strip_image_sequences,
};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
    let text = std::fs::read_to_string(format!("{path}{name}.json")).unwrap_or_else(|error| {
        panic!("read fixture {name}.json: {error}; run tools/gen-golden.mjs")
    });
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture {name}.json: {error}"))
}

fn number(value: &Value, key: &str) -> f64 {
    value[key]
        .as_f64()
        .unwrap_or_else(|| panic!("{key} is not a number in {value}"))
}

fn integer(value: &Value, key: &str) -> u64 {
    value[key]
        .as_u64()
        .unwrap_or_else(|| panic!("{key} is not an integer in {value}"))
}

fn text(value: &Value, key: &str) -> String {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is not a string in {value}"))
        .to_string()
}

fn optional_integer(value: &Value, key: &str) -> Option<u64> {
    match &value[key] {
        Value::Null => None,
        Value::Number(_) => Some(integer(value, key)),
        other => panic!("{key} is not an optional integer in {value}: {other}"),
    }
}

fn dimensions_of(value: &Value) -> ImageDimensions {
    ImageDimensions {
        width_px: integer(value, "widthPx"),
        height_px: integer(value, "heightPx"),
    }
}

fn cell_size_of(value: &Value) -> CellSize {
    CellSize {
        width_px: integer(value, "widthPx") as usize,
        height_px: integer(value, "heightPx") as usize,
    }
}

fn extent_of(value: &Value) -> Option<(isize, isize, usize, Option<usize>)> {
    if value.is_null() {
        return None;
    }
    Some((
        value["firstRow"].as_i64().expect("firstRow") as isize,
        value["lastRow"].as_i64().expect("lastRow") as isize,
        integer(value, "startCol") as usize,
        optional_integer(value, "endCol").map(|end| end as usize),
    ))
}

fn mismatch(mismatches: &mut Vec<String>, what: String, expected: &str, actual: &str) {
    if mismatches.len() < 20 {
        mismatches.push(format!("{what}: expected {expected:?} got {actual:?}"));
    }
}

fn report(section: &str, mismatches: Vec<String>, cases: usize) {
    assert!(
        mismatches.is_empty(),
        "{} {section} mismatches out of {cases} cases:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// `calculateImageCellSize` over the image-size x width x height x cell-size x mode grid, plus
/// `calculateImageRows` for the same inputs.
#[test]
fn cell_sizes_match_the_oracle() {
    let data = fixture("terminal_image");
    let cases = data["cellSizes"].as_array().expect("cellSizes array");
    let mut mismatches = Vec::new();
    for case in cases {
        let image = dimensions_of(&case["image"]);
        let cell = cell_size_of(&case["cell"]);
        let max_width = number(case, "maxWidthCells");
        let max_height = match &case["maxHeightCells"] {
            Value::Null => None,
            Value::Number(_) => Some(number(case, "maxHeightCells")),
            other => panic!("maxHeightCells is not an optional number: {other}"),
        };
        let optimize = case["optimizeAspectRatio"]
            .as_bool()
            .expect("optimize flag");
        let expected = &case["size"];
        let actual = calculate_image_cell_size(image, max_width, max_height, cell, optimize);
        let wanted = ImageCellSize {
            columns: integer(expected, "columns") as usize,
            rows: integer(expected, "rows") as usize,
        };
        if actual != wanted {
            mismatch(
                &mut mismatches,
                format!(
                    "calculateImageCellSize({image:?}, {max_width}, {max_height:?}, {cell:?}, {optimize})"
                ),
                &format!("{wanted:?}"),
                &format!("{actual:?}"),
            );
        }
        let rows = calculate_image_rows(image, max_width, cell);
        let wanted_rows = integer(case, "rows") as usize;
        if rows != wanted_rows {
            mismatch(
                &mut mismatches,
                format!("calculateImageRows({image:?}, {max_width}, {cell:?})"),
                &wanted_rows.to_string(),
                &rows.to_string(),
            );
        }
    }
    report("cellSizes", mismatches, cases.len());
}

/// `encodeKitty` over the payload and option matrix, including the 4096-character chunk boundary.
#[test]
fn kitty_sequences_match_the_oracle() {
    let data = fixture("terminal_image");
    let cases = data["kitty"].as_array().expect("kitty array");
    let mut mismatches = Vec::new();
    for case in cases {
        // The fixture carries `decodedBytes` so a failure says which payload size disagreed.
        let decoded_bytes = integer(case, "decodedBytes") as usize;
        let options = &case["options"];
        let options = KittyEncodeOptions {
            columns: optional_integer(options, "columns").map(|columns| columns as usize),
            rows: optional_integer(options, "rows").map(|rows| rows as usize),
            image_id: optional_integer(options, "imageId"),
            move_cursor: options["moveCursor"].as_bool(),
        };
        let sequence = encode_kitty(&payload(case), &options);
        let expected = text(case, "sequence");
        if sequence != expected {
            mismatch(
                &mut mismatches,
                format!("encodeKitty({decoded_bytes} bytes, {options:?})"),
                &expected,
                &sequence,
            );
        }
    }
    report("kitty", mismatches, cases.len());
}

/// The base64 payload a kitty/iterm2 fixture case encodes: the original's input, rebuilt from the
/// deterministic generator rather than stored twice.
fn payload(case: &Value) -> String {
    let decoded_bytes = integer(case, "decodedBytes") as usize;
    let mut bytes = Vec::with_capacity(decoded_bytes);
    for index in 0..decoded_bytes {
        bytes.push(((index * 7 + decoded_bytes) & 0xff) as u8);
    }
    dpi_tui::base64_encode(&bytes)
}

fn iterm2_dimension(value: &Value) -> Iterm2Dimension {
    match value {
        Value::Number(number) => {
            // `usize::try_from` rather than `as usize`: a cell count is small, and a silent
            // truncation on a 32-bit target would be a wrong sequence rather than a loud failure.
            Iterm2Dimension::Cells(
                usize::try_from(number.as_u64().expect("cell count"))
                    .expect("cell count fits usize"),
            )
        }
        Value::String(name) if name == "auto" => Iterm2Dimension::Auto,
        other => panic!("unexpected iTerm2 dimension {other}"),
    }
}

/// `encodeITerm2` over the payload and option matrix, including the `size=` and `name=` fields.
#[test]
fn iterm2_sequences_match_the_oracle() {
    let data = fixture("terminal_image");
    let cases = data["iterm2"].as_array().expect("iterm2 array");
    let mut mismatches = Vec::new();
    for case in cases {
        let decoded_bytes = integer(case, "decodedBytes") as usize;
        let options = &case["options"];
        let options = Iterm2EncodeOptions {
            width: options.get("width").map(iterm2_dimension),
            height: options.get("height").map(iterm2_dimension),
            name: options["name"].as_str().map(str::to_string),
            preserve_aspect_ratio: options["preserveAspectRatio"].as_bool(),
            inline: options["inline"].as_bool(),
        };
        let sequence = encode_iterm2(&payload(case), &options);
        let expected = text(case, "sequence");
        if sequence != expected {
            mismatch(
                &mut mismatches,
                format!("encodeITerm2({decoded_bytes} bytes, {options:?})"),
                &expected,
                &sequence,
            );
        }
    }
    report("iterm2", mismatches, cases.len());
}

/// The four format header parsers over real headers, truncations and corruptions.
#[test]
fn image_dimensions_match_the_oracle() {
    let data = fixture("terminal_image");
    let cases = data["dimensions"].as_array().expect("dimensions array");
    let mut mismatches = Vec::new();
    for case in cases {
        let input = text(case, "data");
        let format = text(case, "format");
        let actual = match format.as_str() {
            "png" => get_png_dimensions(&input),
            "gif" => get_gif_dimensions(&input),
            "jpeg" => get_jpeg_dimensions(&input),
            "webp" => get_webp_dimensions(&input),
            other => panic!("unexpected format {other}"),
        };
        let expected = if case["dimensions"]["ok"].as_bool().expect("ok flag") {
            match &case["dimensions"]["value"] {
                Value::Null => None,
                value => Some(dimensions_of(value)),
            }
        } else {
            panic!(
                "the original threw on {format} {}: {input:?}",
                case["length"]
            );
        };
        if actual != expected {
            mismatch(
                &mut mismatches,
                format!("get_{format}_dimensions({:?})", case["length"]),
                &format!("{expected:?}"),
                &format!("{actual:?}"),
            );
        }
    }
    report("dimensions", mismatches, cases.len());
}

/// Register the images the fixture's lines refer to, in the fixture's order.
///
/// The registry is thread-local and cargo gives each test its own thread, so a test that registers
/// them sees them and no other test does.
fn register_fixture_images(data: &Value) {
    for metadata in data["registry"].as_array().expect("registry array") {
        register_kitty_image_metadata(KittyImageMetadata {
            image_id: integer(metadata, "imageId"),
            columns: integer(metadata, "columns") as usize,
            rows: integer(metadata, "rows") as usize,
            width_px: integer(metadata, "widthPx") as usize,
            height_px: integer(metadata, "heightPx") as usize,
        });
    }
}

/// Image-line detection, stripping, and the extent each line covers. Registers the fixture's images
/// first: these lines carry only `i=<id>`.
#[test]
fn image_lines_match_the_oracle() {
    let data = fixture("terminal_image");
    register_fixture_images(&data);

    let cases = data["lines"].as_array().expect("lines array");
    let mut mismatches = Vec::new();
    for case in cases {
        let line = text(case, "line");
        let label = format!("line {line:?}");

        let detected = is_image_line(&line);
        let expected_detected = case["isImageLine"].as_bool().expect("isImageLine flag");
        if detected != expected_detected {
            mismatch(
                &mut mismatches,
                format!("{label} isImageLine"),
                &expected_detected.to_string(),
                &detected.to_string(),
            );
        }

        let stripped = strip_image_sequences(&line);
        let expected_stripped = text(case, "stripped");
        if stripped != expected_stripped {
            mismatch(
                &mut mismatches,
                format!("{label} stripImageSequences"),
                &expected_stripped,
                &stripped,
            );
        }

        let expected_extent = if case["extent"]["ok"].as_bool().expect("extent ok") {
            extent_of(&case["extent"]["value"])
        } else {
            panic!("the original threw on {label}");
        };
        let actual_extent = get_image_line_extent(&line).map(|extent| {
            (
                extent.first_row,
                extent.last_row,
                extent.start_col,
                extent.end_col,
            )
        });
        if actual_extent != expected_extent {
            mismatch(
                &mut mismatches,
                format!("{label} getImageLineExtent"),
                &format!("{expected_extent:?}"),
                &format!("{actual_extent:?}"),
            );
        }
    }
    report("lines", mismatches, cases.len());
}

fn capabilities_of(value: &Value) -> TerminalCapabilities {
    let images = match &value["images"] {
        Value::Null => None,
        Value::String(name) => Some(match name.as_str() {
            "kitty" => ImageProtocol::Kitty,
            "iterm2" => ImageProtocol::Iterm2,
            other => panic!("unexpected image protocol {other}"),
        }),
        other => panic!("unexpected images value {other}"),
    };
    TerminalCapabilities {
        images,
        true_color: value["trueColor"].as_bool().expect("trueColor flag"),
        hyperlinks: value["hyperlinks"].as_bool().expect("hyperlinks flag"),
    }
}

/// Placement-only re-emission and cropping, over the same registered images.
#[test]
fn placements_and_crops_match_the_oracle() {
    let data = fixture("terminal_image");
    register_fixture_images(&data);
    let cases = data["placements"].as_array().expect("placements array");
    let mut mismatches = Vec::new();
    for case in cases {
        let line = text(case, "line");
        let actual = if case["placement"]["ok"].as_bool().expect("ok flag") {
            match &case["placement"]["value"] {
                Value::Null => None,
                value => Some(value),
            }
        } else {
            panic!("the original threw on placement {line:?}");
        };
        let placement = get_kitty_image_placement(&line);
        match (actual, &placement) {
            (None, None) => {}
            (Some(expected), Some(actual)) => {
                let wanted = (
                    integer(expected, "imageId"),
                    integer(expected, "transmissionBytes") as usize,
                    integer(expected, "estimatedDecodedBytes"),
                    integer(expected, "rows") as usize,
                    text(expected, "sequence"),
                    text(expected, "replacementLine"),
                );
                let got = (
                    actual.image_id,
                    actual.transmission_bytes,
                    actual.estimated_decoded_bytes,
                    actual.rows,
                    actual.sequence.clone(),
                    actual.replacement_line.clone(),
                );
                if wanted != got {
                    mismatch(
                        &mut mismatches,
                        format!("getKittyImagePlacement({line:?})"),
                        &format!("{wanted:?}"),
                        &format!("{got:?}"),
                    );
                }
            }
            (expected, actual) => mismatch(
                &mut mismatches,
                format!("getKittyImagePlacement({line:?}) present"),
                &format!("{}", expected.is_some()),
                &format!("{}", actual.is_some()),
            ),
        }

        for crop in case["crops"].as_array().expect("crops array") {
            let hidden = crop["hiddenRows"].as_i64().expect("hiddenRows");
            let visible = crop["visibleRows"].as_i64().expect("visibleRows");
            let expected = text(crop, "line");
            let got = crop_kitty_image_line(&line, hidden, visible);
            if got != expected {
                mismatch(
                    &mut mismatches,
                    format!("cropKittyImageLine({line:?}, {hidden}, {visible})"),
                    &expected,
                    &got,
                );
            }
        }
    }
    report("placements", mismatches, cases.len());
}

/// `hyperlink` at the `MAX_HYPERLINK_URL_LENGTH` boundary, and `imageFallback` with and without
/// hyperlinks.
#[test]
fn hyperlinks_and_fallbacks_match_the_oracle() {
    let data = fixture("terminal_image");
    let mut mismatches = Vec::new();

    let cases = data["hyperlinks"].as_array().expect("hyperlinks array");
    for case in cases {
        let label = text(case, "text");
        let url = text(case, "url");
        let expected = text(case, "out");
        let got = dpi_tui::terminal_image::hyperlink(&label, &url);
        if got != expected {
            mismatch(
                &mut mismatches,
                format!("hyperlink({label:?}, {} chars)", url.len()),
                &expected,
                &got,
            );
        }
    }

    let cases = data["fallbacks"].as_array().expect("fallbacks array");
    for case in cases {
        set_capabilities(TerminalCapabilities {
            images: None,
            true_color: false,
            hyperlinks: case["hyperlinks"].as_bool().expect("hyperlinks flag"),
        });
        let mime_type = text(case, "mimeType");
        let filename = case["filename"].as_str();
        let dimensions = match &case["dimensions"] {
            Value::Null => None,
            value => Some(dimensions_of(value)),
        };
        let expected = text(case, "out");
        let got = image_fallback(&mime_type, dimensions, filename);
        if got != expected {
            mismatch(
                &mut mismatches,
                format!("imageFallback({mime_type:?}, {dimensions:?}, {filename:?})"),
                &expected,
                &got,
            );
        }
    }
    set_capabilities(TerminalCapabilities::default());
    report("hyperlinks", mismatches, cases.len());
}

/// `renderImage`: the sizing and the encoder composed, for both protocols.
#[test]
fn render_image_matches_the_oracle() {
    let data = fixture("terminal_image");
    let cases = data["render"].as_array().expect("render array");
    let mut mismatches = Vec::new();
    for case in cases {
        let protocol = match text(case, "protocol").as_str() {
            "kitty" => ImageProtocol::Kitty,
            "iterm2" => ImageProtocol::Iterm2,
            other => panic!("unexpected protocol {other}"),
        };
        set_capabilities(TerminalCapabilities {
            images: Some(protocol),
            true_color: true,
            hyperlinks: true,
        });
        set_cell_dimensions(CellSize::default());

        let image = dimensions_of(&case["image"]);
        let options = &case["options"];
        let options = ImageRenderOptions {
            max_width_cells: options["maxWidthCells"].as_f64(),
            max_height_cells: options["maxHeightCells"].as_f64(),
            preserve_aspect_ratio: options["preserveAspectRatio"].as_bool(),
            image_id: optional_integer(options, "imageId"),
            move_cursor: options["moveCursor"].as_bool(),
        };
        let expected = if case["rendered"]["ok"].as_bool().expect("ok flag") {
            match &case["rendered"]["value"] {
                Value::Null => None,
                value => Some(value),
            }
        } else {
            panic!("the original threw on render {image:?}");
        };
        let actual = render_image("AAAA", image, &options);
        match (expected, &actual) {
            (None, None) => {}
            (Some(expected), Some(actual)) => {
                let wanted = (
                    text(expected, "sequence"),
                    integer(expected, "columns") as usize,
                    integer(expected, "rows") as usize,
                    optional_integer(expected, "imageId"),
                );
                let got = (
                    actual.sequence.clone(),
                    actual.columns,
                    actual.rows,
                    actual.image_id,
                );
                if wanted != got {
                    mismatch(
                        &mut mismatches,
                        format!("renderImage({protocol:?}, {image:?}, {options:?})"),
                        &format!("{wanted:?}"),
                        &format!("{got:?}"),
                    );
                }
            }
            (expected, actual) => mismatch(
                &mut mismatches,
                format!("renderImage({protocol:?}, {image:?}) present"),
                &format!("{}", expected.is_some()),
                &format!("{}", actual.is_some()),
            ),
        }
    }
    set_capabilities(TerminalCapabilities::default());
    report("render", mismatches, cases.len());
}

#[test]
fn capability_detection_matches_the_oracle() {
    let data = fixture("terminal_image");
    let cases = data["capabilities"].as_array().expect("capabilities array");
    let mut mismatches = Vec::new();
    for case in cases {
        let environment: Vec<(String, String)> = case["env"]
            .as_object()
            .expect("env object")
            .iter()
            .map(|(name, value)| (name.clone(), value.as_str().expect("env value").to_string()))
            .collect();
        let lookup = |name: &str| {
            environment
                .iter()
                .find(|(candidate, _)| candidate == name)
                .map(|(_, value)| value.clone())
        };
        let tmux = case["tmux"].as_bool().expect("tmux flag");

        for (platform, windows_console) in [("linux", false), ("win32", true)] {
            let actual = detect_capabilities(&lookup, windows_console, &|| tmux);
            let expected = capabilities_of(&case[platform]);
            if actual != expected {
                mismatch(
                    &mut mismatches,
                    format!("detectCapabilities({platform}, env {environment:?}, tmux {tmux})"),
                    &format!("{expected:?}"),
                    &format!("{actual:?}"),
                );
            }
        }
    }
    report("capabilities", mismatches, cases.len());
}
