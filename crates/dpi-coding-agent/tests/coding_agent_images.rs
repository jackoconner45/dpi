// The oracle: the image pipeline against the answers the real TypeScript gives.
//
// Every expectation in `tests/fixtures/coding_agent_images.json` was recorded by
// `tools/suites/coding_agent_images.mjs`, driving the modules the coding agent itself uses. The
// pipeline loads `@silvia-odwyer/photon-node`, a WASM build of photon-rs, which this port replaces
// with the same decisions expressed against the `image` crate. So the comparison is:
//
//   * **decisions, dimensions and formats are compared exactly**: which EXIF orientation a file
//     declares and what transform it applies (pixel for pixel, because that transform is pure
//     arithmetic on RGBA bytes), when an image is resized at all, to which width and height, in
//     which of PNG/JPEG, the base64 payload the unchanged path returns, the two omission messages,
//     the MIME normalisation, the dimension note's text, and every block decision
//     `tool-result-images.ts` makes;
//   * **resampled pixels are not compared.** The `image` crate's Lanczos3 and PNG/JPEG encoders are
//     not photon's, so a re-encoded payload is asserted only to be a decodable image of exactly the
//     recorded dimensions, in the recorded format. No test in this file may start comparing those
//     bytes.
//
// `every_read_tool_case_matches` goes one layer up: the suite runs the original's `read.ts` against
// real files and records the blocks, the notes and the details it replies with, including the
// selected model's resize profile and a model that takes no image input. The attachment is still
// compared the same way - byte for byte when the original kept the file's own bytes, by dimensions
// and format when it re-encoded.

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use dpi_agent::AgentTool;
use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::model::ModelImageResizeOptions;
use dpi_ai_core::{
    CancelToken, ImageContent, JsonObject, JsonValue, ModelInputModality, TextContent,
};
use dpi_coding_agent::core::tools::read::{LocalReadOperations, ReadToolOptions, execute_read};
use dpi_coding_agent::core::tools::tool_definition_wrapper::ToolInvocation;
use dpi_coding_agent::extensions::{
    AgentToolCallOutcome, ExecuteToolOptions, ExtensionHost, ExtensionMode, ExtensionToolContext,
    ToolModel,
};
use dpi_coding_agent::utils::exif_orientation::{apply_exif_orientation, get_exif_orientation};
use dpi_coding_agent::utils::image_convert::{convert_to_png, load_png_transcoder};
use dpi_coding_agent::utils::image_process::{
    ProcessImageOptions, ProcessImageResult, process_image,
};
use dpi_coding_agent::utils::image_resize::{format_dimension_note, resize_image};
use dpi_coding_agent::utils::image_resize_core::{ImageResizeOptions, resize_image_in_process};
use dpi_coding_agent::utils::photon::PhotonImage;
use dpi_coding_agent::utils::tool_result_images::{
    NormalizeToolResultImagesOptions, ToolResultContent, normalize_tool_result_images,
};
use dpi_tui::base64::base64_decode;
use serde_json::Value;

/// The fixture.
fn fixture() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_images.json");
    let text = std::fs::read_to_string(&path).expect(
        "run `node tools/suites/coding_agent_images.mjs crates/dpi-coding-agent/tests/fixtures/coding_agent_images.json`",
    );
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// The base64 of an image the fixture recorded.
fn image(fixture: &Value, name: &str) -> String {
    fixture["images"][name]
        .as_str()
        .unwrap_or_else(|| panic!("the fixture records no image {name:?}"))
        .to_owned()
}

fn image_bytes(fixture: &Value, name: &str) -> Vec<u8> {
    base64_decode(&image(fixture, name))
}

/// Lowercase hex, the form the fixture stores pixel buffers and signatures in.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The eight-byte prefix the fixture records as a payload's `magic`.
fn magic(data: &[u8]) -> String {
    hex(&data[..data.len().min(8)])
}

/// Resize options as the fixture records them, or `None` for the defaults.
fn resize_options(value: &Value) -> Option<ImageResizeOptions> {
    if value.is_null() {
        return None;
    }
    let number = |field: &str| value.get(field).and_then(Value::as_f64);
    Some(ImageResizeOptions {
        max_width: number("maxWidth"),
        max_height: number("maxHeight"),
        max_bytes: number("maxBytes"),
        jpeg_quality: number("jpegQuality"),
    })
}

/// The dimensions a payload decodes to, which is how a resized image is checked without comparing
/// its pixels.
fn decode_dimensions(data: &[u8]) -> (u32, u32) {
    let decoded = PhotonImage::from_bytes(data).expect("the returned payload is a decodable image");
    (decoded.width(), decoded.height())
}

#[test]
fn every_exif_case_applies_the_recorded_transform() {
    let fixture = fixture();
    let grid = image_bytes(&fixture, "gridPng3x2");

    for case in fixture["orientation"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let file = base64_decode(case["file"].as_str().expect("file bytes"));
        let orientation = case["orientation"].as_u64().expect("an orientation");

        assert_eq!(
            u64::from(get_exif_orientation(&file)),
            orientation,
            "{name}: the declared orientation differs"
        );

        let decoded = PhotonImage::from_bytes(&grid).expect("the grid PNG decodes");
        let transformed = apply_exif_orientation(decoded, &file);
        assert_eq!(
            transformed.width(),
            case["width"].as_u64().expect("a width") as u32,
            "{name}: width"
        );
        assert_eq!(
            transformed.height(),
            case["height"].as_u64().expect("a height") as u32,
            "{name}: height"
        );
        // The transform is arithmetic on RGBA bytes, so this is compared exactly: the recorded
        // pixels come from the original's own index maps, not from photon's resampler.
        assert_eq!(
            hex(transformed.raw_pixels()),
            case["pixels"].as_str().expect("pixels"),
            "{name}: the transform's pixels"
        );
        // The original mutates the image for 2, 3 and 4 and builds a new one for 5 to 8, which is
        // what its caller uses to decide whether to free the old object.
        assert_eq!(
            !case["sameImage"].as_bool().expect("sameImage"),
            (5..=8).contains(&orientation),
            "{name}: the rotations build a new image, the mirrors do not"
        );
    }
}

#[test]
fn every_resize_case_decides_the_recorded_dimensions_and_format() {
    let fixture = fixture();

    for case in fixture["resizeCases"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let input = image_bytes(&fixture, case["image"].as_str().expect("an image"));
        let mime_type = case["mimeType"].as_str().expect("a MIME type");
        let options = resize_options(&case["options"]);
        let result = resize_image_in_process(&input, mime_type, options.as_ref());

        let expected = &case["result"];
        if expected.is_null() {
            assert!(
                result.is_none(),
                "{name}: the original answered null, this port did not"
            );
            continue;
        }
        let result =
            result.unwrap_or_else(|| panic!("{name}: the original resized, this port did not"));

        assert_eq!(
            result.was_resized,
            expected["wasResized"].as_bool().expect("wasResized"),
            "{name}: wasResized"
        );
        assert_eq!(
            result.width,
            expected["width"].as_f64().expect("width"),
            "{name}: width"
        );
        assert_eq!(
            result.height,
            expected["height"].as_f64().expect("height"),
            "{name}: height"
        );
        assert_eq!(
            result.original_width,
            expected["originalWidth"].as_f64().expect("originalWidth"),
            "{name}: originalWidth"
        );
        assert_eq!(
            result.original_height,
            expected["originalHeight"].as_f64().expect("originalHeight"),
            "{name}: originalHeight"
        );
        assert_eq!(
            result.mime_type,
            expected["mimeType"].as_str().expect("mimeType"),
            "{name}: the format decision"
        );

        let data = base64_decode(&result.data);
        if expected["dataEqualsInput"]
            .as_bool()
            .expect("dataEqualsInput")
        {
            // The unchanged path returns the caller's own bytes, so it is compared byte for byte.
            assert_eq!(
                result.data,
                image(&fixture, case["image"].as_str().expect("an image")),
                "{name}: an image inside every limit must come back untouched"
            );
        } else {
            assert_eq!(
                decode_dimensions(&data),
                (result.width as u32, result.height as u32),
                "{name}: the payload is not an image of the decided dimensions"
            );
        }
    }
}

#[test]
fn every_conversion_case_produces_the_recorded_format() {
    let fixture = fixture();

    for case in fixture["conversionCases"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let input = image(&fixture, case["image"].as_str().expect("an image"));
        let mime_type = case["mimeType"].as_str().expect("a MIME type");
        let result = convert_to_png(&input, mime_type);

        let expected = &case["result"];
        if expected.is_null() {
            assert!(result.is_none(), "{name}: the original answered null");
            continue;
        }
        let result = result.expect("the original converted");
        assert_eq!(
            result.mime_type,
            expected["mimeType"].as_str().expect("mimeType"),
            "{name}: mimeType"
        );
        let data = base64_decode(&result.data);
        assert_eq!(
            magic(&data),
            expected["pngMagic"].as_str().expect("pngMagic"),
            "{name}: a converted payload must be a PNG"
        );
        if expected["dataEqualsInput"]
            .as_bool()
            .expect("dataEqualsInput")
        {
            assert_eq!(
                result.data, input,
                "{name}: a PNG payload is returned untouched"
            );
        }
    }
}

#[test]
fn the_transcoder_converts_or_answers_none() {
    let fixture = fixture();
    let transcoder = load_png_transcoder().expect("the port always has a decoder");

    for case in fixture["transcoderCases"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let input = image(&fixture, case["image"].as_str().expect("an image"));
        let mime_type = case["mimeType"].as_str().expect("a MIME type");
        let output = transcoder(&input, mime_type);

        let expected = &case["output"];
        if expected.is_null() {
            assert!(output.is_none(), "{name}: the original answered null");
            continue;
        }
        let output = output.expect("the original converted");
        let data = base64_decode(&output);
        assert_eq!(
            magic(&data),
            expected["pngMagic"].as_str().expect("pngMagic"),
            "{name}: the transcoder's payload"
        );
        assert_eq!(
            output == input,
            expected["dataEqualsInput"]
                .as_bool()
                .expect("dataEqualsInput"),
            "{name}: whether the transcoder reused the input"
        );
    }
}

#[test]
fn every_process_case_matches() {
    let fixture = fixture();

    for case in fixture["processCases"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let input = image_bytes(&fixture, case["image"].as_str().expect("an image"));
        let mime_type = case["mimeType"].as_str().expect("a MIME type");
        let recorded = &case["options"];
        let options = ProcessImageOptions {
            auto_resize_images: if recorded.is_null() {
                None
            } else {
                recorded["autoResizeImages"].as_bool()
            },
            resize_options: if recorded.is_null() {
                None
            } else {
                resize_options(&recorded["resizeOptions"])
            },
        };
        let result = process_image(&input, mime_type, Some(&options));
        let expected = &case["result"];

        match (&result, expected["ok"].as_bool().expect("ok")) {
            (ProcessImageResult::Ok { .. }, false) => {
                panic!("{name}: the original omitted the image")
            }
            (ProcessImageResult::Err { .. }, true) => {
                panic!("{name}: the original kept the image")
            }
            (ProcessImageResult::Err { message }, false) => assert_eq!(
                message,
                expected["message"].as_str().expect("a message"),
                "{name}: the omission message"
            ),
            (
                ProcessImageResult::Ok {
                    data,
                    mime_type: output_mime_type,
                    hints,
                },
                true,
            ) => {
                assert_eq!(
                    output_mime_type,
                    expected["mimeType"].as_str().expect("mimeType"),
                    "{name}: mimeType"
                );
                let expected_hints: Vec<&str> = expected["hints"]
                    .as_array()
                    .expect("hints")
                    .iter()
                    .map(|hint| hint.as_str().expect("a hint"))
                    .collect();
                assert_eq!(*hints, expected_hints, "{name}: hints");
                assert_eq!(
                    magic(&base64_decode(data)),
                    expected["magic"].as_str().expect("magic"),
                    "{name}: the payload's format"
                );
                let input_base64 = image(&fixture, case["image"].as_str().expect("an image"));
                assert_eq!(
                    *data == input_base64,
                    expected["dataEqualsInput"]
                        .as_bool()
                        .expect("dataEqualsInput"),
                    "{name}: whether the bytes were left alone"
                );
            }
        }
    }
}

#[test]
fn every_dimension_note_matches() {
    let fixture = fixture();

    for case in fixture["dimensionNoteCases"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let note =
            format_dimension_note(&dpi_coding_agent::utils::image_resize_core::ResizedImage {
                data: String::new(),
                mime_type: "image/png".to_owned(),
                original_width: case["originalWidth"].as_f64().expect("originalWidth"),
                original_height: case["originalHeight"].as_f64().expect("originalHeight"),
                width: case["width"].as_f64().expect("width"),
                height: case["height"].as_f64().expect("height"),
                was_resized: case["wasResized"].as_bool().expect("wasResized"),
            });
        assert_eq!(
            note.as_deref(),
            case["note"].as_str(),
            "{name}: the dimension note"
        );
    }
}

#[test]
fn every_tool_result_case_matches() {
    let fixture = fixture();

    for case in fixture["toolResultCases"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        let content = tool_result_content(&fixture, case["content"].as_array().expect("content"));
        let recorded = &case["options"];
        let options = if recorded.is_null() {
            None
        } else {
            Some(NormalizeToolResultImagesOptions {
                auto_resize_images: recorded["autoResizeImages"].as_bool(),
                resize_options: if recorded["resizeOptions"].is_null() {
                    None
                } else {
                    Some(
                        serde_json::from_value::<ModelImageResizeOptions>(
                            recorded["resizeOptions"].clone(),
                        )
                        .expect("a resize profile"),
                    )
                },
            })
        };

        let normalized = normalize_tool_result_images(&content, options.as_ref());

        let expected_same = case["sameArray"].as_bool().expect("sameArray");
        assert_eq!(
            matches!(normalized, Cow::Borrowed(_)),
            expected_same,
            "{name}: whether the array was handed back untouched"
        );
        if expected_same {
            assert_eq!(
                normalized.as_ref(),
                content.as_slice(),
                "{name}: an untouched array must be the same blocks"
            );
        }

        let blocks = normalized.as_ref();
        let expected_blocks = case["blocks"].as_array().expect("blocks");
        assert_eq!(
            blocks.len(),
            expected_blocks.len(),
            "{name}: the block count"
        );
        for (block, expected) in blocks.iter().zip(expected_blocks) {
            match (block, expected["type"].as_str().expect("a block type")) {
                (UserContentBlock::Image(image), "image") => {
                    assert_eq!(
                        image.mime_type,
                        expected["mimeType"].as_str().expect("mimeType"),
                        "{name}: a block's mimeType"
                    );
                    let data = base64_decode(&image.data);
                    assert_eq!(
                        magic(&data),
                        expected["pngMagic"].as_str().expect("pngMagic"),
                        "{name}: a block's payload format"
                    );
                    let dimensions = if expected["dimensions"].is_null() {
                        None
                    } else {
                        Some(decode_dimensions(&data))
                    };
                    let expected_dimensions = if expected["dimensions"].is_null() {
                        None
                    } else {
                        Some((
                            expected["dimensions"]["width"].as_u64().expect("width") as u32,
                            expected["dimensions"]["height"].as_u64().expect("height") as u32,
                        ))
                    };
                    assert_eq!(
                        dimensions, expected_dimensions,
                        "{name}: a block's dimensions"
                    );
                    // `true` says the block still carries bytes the caller supplied; a resized or
                    // converted block carries this port's own pixels, whose bytes are not compared.
                    let inputs: Vec<&str> = fixture["images"]
                        .as_object()
                        .expect("images")
                        .values()
                        .filter_map(Value::as_str)
                        .collect();
                    assert_eq!(
                        inputs.contains(&image.data.as_str()),
                        expected["dataIsOneOfTheInputs"]
                            .as_bool()
                            .expect("dataIsOneOfTheInputs"),
                        "{name}: whether a block kept the caller's bytes"
                    );
                }
                (UserContentBlock::Text(text), "text") => assert_eq!(
                    text.text,
                    expected["text"].as_str().expect("text"),
                    "{name}: a text block"
                ),
                _ => panic!("{name}: block kinds differ"),
            }
        }
    }
}

/// The blocks a tool-result case records, as the crate's own content type.
fn tool_result_content(fixture: &Value, entries: &[Value]) -> Vec<ToolResultContent> {
    entries
        .iter()
        .map(|entry| match entry.get("text") {
            Some(text) => {
                UserContentBlock::Text(TextContent::new(text.as_str().expect("a text block")))
            }
            None => UserContentBlock::Image(ImageContent::new(
                image(fixture, entry["image"].as_str().expect("an image name")),
                entry["mimeType"].as_str().expect("a MIME type"),
            )),
        })
        .collect()
}

#[test]
fn the_worker_thread_makes_the_same_decision_as_the_in_process_call() {
    let fixture = fixture();
    let input = image_bytes(&fixture, "grayPng100x100");
    let options = ImageResizeOptions {
        max_width: Some(50.0),
        max_height: Some(50.0),
        max_bytes: Some(1024.0 * 1024.0),
        jpeg_quality: None,
    };

    let in_process =
        resize_image_in_process(&input, "image/png", Some(&options)).expect("a resize");
    let worker = resize_image(&input, "image/png", Some(&options)).expect("a resize");

    assert_eq!(worker.was_resized, in_process.was_resized);
    assert_eq!(worker.width, in_process.width);
    assert_eq!(worker.height, in_process.height);
    assert_eq!(worker.mime_type, in_process.mime_type);
}

#[test]
fn the_png_transcoder_is_registered_once_and_only_for_kitty() {
    use dpi_tui::terminal_image::{ImageProtocol, TerminalCapabilities};

    // No image protocol: nothing to register, so the caller is not told to re-render.
    dpi_tui::set_capabilities(TerminalCapabilities {
        images: None,
        ..TerminalCapabilities::default()
    });
    let mut called = false;
    dpi_coding_agent::utils::image_convert::ensure_png_transcoder(|| called = true);
    assert!(!called, "a terminal that draws no images must not register");

    // Kitty: the transcoder is registered and the caller is told once.
    dpi_tui::set_capabilities(TerminalCapabilities {
        images: Some(ImageProtocol::Kitty),
        ..TerminalCapabilities::default()
    });
    let mut registrations = 0;
    dpi_coding_agent::utils::image_convert::ensure_png_transcoder(|| registrations += 1);
    assert_eq!(registrations, 1, "the first call registers");
    dpi_coding_agent::utils::image_convert::ensure_png_transcoder(|| registrations += 1);
    assert_eq!(
        registrations, 1,
        "a registered transcoder is not registered twice"
    );
}

// -------------------------------------------------------------------------------------------------
// `read.ts`'s image branch, against the replies the original gives.
// -------------------------------------------------------------------------------------------------

/// The host `read.ts` reads `ctx` through: a working directory and, when the session has one, the
/// selected model.
struct ReadHost {
    cwd: String,
    model: Option<ToolModel>,
}

impl ExtensionHost for ReadHost {
    fn mode(&self) -> ExtensionMode {
        ExtensionMode::Print
    }

    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn is_idle(&self) -> bool {
        true
    }

    fn is_project_trusted(&self) -> bool {
        true
    }

    fn model(&self) -> Option<(&str, &str)> {
        self.model
            .as_ref()
            .map(|model| (model.provider.as_str(), model.id.as_str()))
    }
}

#[async_trait::async_trait]
impl ExtensionToolContext for ReadHost {
    fn tools(&self) -> Vec<Arc<dyn AgentTool>> {
        Vec::new()
    }

    fn selected_model(&self) -> Option<&ToolModel> {
        self.model.as_ref()
    }

    async fn execute_tool(
        &self,
        _name: &str,
        _arguments: JsonValue,
        _options: ExecuteToolOptions,
    ) -> AgentToolCallOutcome {
        panic!("the read tool runs no nested call")
    }
}

/// A recorded `ctx.model` as the facts a tool reads.
fn tool_model(value: &serde_json::Value) -> Option<ToolModel> {
    if value.is_null() {
        return None;
    }
    let input = value["input"]
        .as_array()
        .expect("a model's input list")
        .iter()
        .map(|modality| match modality.as_str().expect("a modality") {
            "text" => ModelInputModality::Text,
            "image" => ModelInputModality::Image,
            other => panic!("unknown modality {other:?}"),
        })
        .collect();
    let input_limits = if value["inputLimits"].is_null() {
        None
    } else {
        Some(
            serde_json::from_value(value["inputLimits"].clone())
                .expect("the recorded input limits parse"),
        )
    };
    Some(ToolModel {
        id: value["id"].as_str().expect("an id").to_owned(),
        provider: value["provider"].as_str().expect("a provider").to_owned(),
        input,
        input_limits,
    })
}

/// The tool options a case recorded, which are the original's `ReadToolOptions`.
fn read_options(value: &serde_json::Value) -> ReadToolOptions {
    if value.is_null() {
        return ReadToolOptions::default();
    }
    ReadToolOptions {
        auto_resize_images: value["autoResizeImages"].as_bool(),
        resize_options: if value["resizeOptions"].is_null() {
            None
        } else {
            Some(
                serde_json::from_value(value["resizeOptions"].clone())
                    .expect("the recorded resize profile parses"),
            )
        },
        operations: None,
    }
}

/// A fixture value as the crate's JSON type, which is what a tool result carries.
fn json_value(value: &Value) -> JsonValue {
    JsonValue::parse(&value.to_string()).expect("the fixture is JSON")
}

#[tokio::test]
async fn every_read_tool_case_matches() {
    let fixture = fixture();
    let directory = std::env::temp_dir().join(format!("dpi-read-images-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("a scratch directory");
    let cwd = directory.to_string_lossy().into_owned();
    let cases = fixture["readToolCases"].as_array().expect("a list");
    assert_eq!(cases.len(), 9, "the recorded case list is complete");

    for case in cases {
        let name = case["name"].as_str().expect("a name");
        let file = directory.join(format!("{name}.bin"));
        std::fs::write(
            &file,
            image_bytes(&fixture, case["image"].as_str().expect("an image")),
        )
        .expect("the image is written");

        let options = read_options(&case["options"]);
        let model = tool_model(&case["model"]);
        let context: Option<Arc<dyn ExtensionToolContext>> =
            if case["withContext"].as_bool().expect("withContext") {
                Some(Arc::new(ReadHost {
                    cwd: cwd.clone(),
                    model: model.clone(),
                }))
            } else {
                None
            };

        let mut arguments = JsonObject::new();
        arguments.insert("path", JsonValue::from(file.to_string_lossy().into_owned()));
        let result = execute_read(
            &cwd,
            &LocalReadOperations,
            options.auto_resize_images.unwrap_or(true),
            options.resize_options.as_ref(),
            ToolInvocation {
                tool_call_id: "read-1".to_owned(),
                arguments: JsonValue::Object(arguments),
                signal: CancelToken::new(),
                on_update: None,
                context,
            },
        )
        .await
        .unwrap_or_else(|failure| panic!("{name}: {}", failure.message));

        let expected_blocks = case["blocks"].as_array().expect("blocks");
        assert_eq!(
            result.content.len(),
            expected_blocks.len(),
            "{name}: the block count"
        );
        for (block, expected) in result.content.iter().zip(expected_blocks) {
            match (block, expected["type"].as_str().expect("a block type")) {
                (UserContentBlock::Text(text), "text") => assert_eq!(
                    text.text,
                    expected["text"].as_str().expect("text"),
                    "{name}: the note"
                ),
                (UserContentBlock::Image(attachment_image), "image") => {
                    assert_eq!(
                        attachment_image.mime_type,
                        expected["mimeType"].as_str().expect("mimeType"),
                        "{name}: the attachment's type"
                    );
                    let data = base64_decode(&attachment_image.data);
                    assert_eq!(
                        magic(&data),
                        expected["pngMagic"].as_str().expect("pngMagic"),
                        "{name}: the attachment's format"
                    );
                    if expected["dataEqualsInput"]
                        .as_bool()
                        .expect("dataEqualsInput")
                    {
                        assert_eq!(
                            attachment_image.data,
                            image(&fixture, case["image"].as_str().expect("an image")),
                            "{name}: an image inside every limit must come back untouched"
                        );
                    } else {
                        assert_eq!(
                            decode_dimensions(&data),
                            (
                                expected["dimensions"]["width"].as_u64().expect("a width") as u32,
                                expected["dimensions"]["height"].as_u64().expect("a height") as u32,
                            ),
                            "{name}: the attachment's dimensions"
                        );
                    }
                }
                _ => panic!("{name}: block kinds differ"),
            }
        }

        // The details are the original's object verbatim: absent when it recorded nothing, and the
        // model that takes no image input otherwise.
        let expected_details = json_value(&case["details"]);
        match (&result.details, &expected_details) {
            (None, JsonValue::Null) => {}
            (Some(details), expected @ JsonValue::Object(_)) => {
                assert_eq!(details, expected, "{name}: details")
            }
            _ => panic!("{name}: details presence differs"),
        }

        // `structuredContent` is what codemode's `image()` accepts: the image's payload with the note
        // beside it, or the plain text. The payload is the block's own, so only its presence is
        // asserted here rather than a second copy of the base64.
        let structured = result
            .structured_content
            .as_ref()
            .unwrap_or_else(|| panic!("{name}: a structured result"));
        let expected_structured = json_value(&case["structured"]);
        match (structured, &expected_structured) {
            (JsonValue::String(text), JsonValue::String(expected)) => {
                assert_eq!(text, expected, "{name}")
            }
            (JsonValue::Object(object), JsonValue::Object(expected)) => {
                assert_eq!(
                    object.get("type").and_then(JsonValue::as_str),
                    Some("image"),
                    "{name}: the structured type"
                );
                assert_eq!(
                    object.get("mimeType"),
                    expected.get("mimeType"),
                    "{name}: the structured mimeType"
                );
                assert_eq!(
                    object.get("note"),
                    expected.get("note"),
                    "{name}: the structured note"
                );
                let attachment = result.content.iter().find_map(|block| match block {
                    UserContentBlock::Image(image) => Some(image),
                    UserContentBlock::Text(_) => None,
                });
                assert_eq!(
                    object.get("data").and_then(JsonValue::as_str),
                    Some(attachment.expect("an image block").data.as_str()),
                    "{name}: the structured payload is the attachment's"
                );
            }
            _ => panic!("{name}: unexpected structured result {structured:?}"),
        }
    }

    std::fs::remove_dir_all(&directory).ok();
}

// -------------------------------------------------------------------------------------------------
// The same cases again, through a live session's tool context.
// -------------------------------------------------------------------------------------------------
//
// `readToolCases` executes the original's `read.ts` definition directly, handing it the recorded
// `ctx`. A live session reaches the same context through the definition's factory
// (`wrapRegisteredTools(..., runner)` in the original; `SessionToolContextSlot` here), which is what
// these cases exercise: the same files, the same selected models, answered by a tool that reads its
// model from the session rather than from a test host.

mod agent_session_support;

use agent_session_support::{
    CannedSummarizer, EmptyResources, MemoryModels, MemorySettings, MemoryStore, ScriptedCompactor,
    ScriptedExtensions, TestPrompt, model as session_model_base,
};
use dpi_coding_agent::core::agent_session::AgentSession;
use dpi_coding_agent::core::agent_session::config::SessionDependencies;
use dpi_coding_agent::core::tools::read::create_read_tool_definition;
use dpi_coding_agent::core::tools::session_tool_context::SessionToolContextSlot;
use dpi_coding_agent::core::tools::tool_definition_wrapper::into_session_definition;

/// A session model carrying the recorded `ctx.model` facts, or `None` when the case records none.
fn session_model(value: &Value) -> Option<dpi_ai_core::Model> {
    let facts = tool_model(value)?;
    let mut model = session_model_base(128_000.0, 8_192.0, false);
    model.id = facts.id.clone();
    model.provider = dpi_ai_core::ProviderId::from(facts.provider.as_str());
    model.input = facts.input.clone();
    model.input_limits = facts.input_limits.clone();
    Some(model)
}

#[tokio::test]
async fn every_recorded_read_case_reproduces_through_a_session_context() {
    let fixture = fixture();
    let directory = std::env::temp_dir().join(format!("dpi-read-session-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("a scratch directory");
    let cwd = directory.to_string_lossy().into_owned();

    for case in fixture["readToolCases"].as_array().expect("a list") {
        let name = case["name"].as_str().expect("a name");
        // A session always has a model, and the tool's own options are not what this test varies:
        // `every_read_tool_case_matches` covers the no-model and no-autoresize cases.
        let Some(model) = session_model(&case["model"]) else {
            continue;
        };
        if !case["options"].is_null() {
            continue;
        }
        let file = directory.join(format!("session-{name}.bin"));
        std::fs::write(
            &file,
            image_bytes(&fixture, case["image"].as_str().expect("an image")),
        )
        .expect("the image is written");

        let slot = SessionToolContextSlot::new(cwd.clone());
        let factory = slot.context_factory();
        let read = into_session_definition(
            create_read_tool_definition(&cwd, ReadToolOptions::default())
                .with_context_factory(factory),
        );
        let session = AgentSession::create(
            SessionDependencies {
                store: MemoryStore::new()
                    as Arc<dyn dpi_coding_agent::core::agent_session::seams::SessionStore>,
                settings: Arc::new(MemorySettings::default())
                    as Arc<dyn dpi_coding_agent::core::agent_session::seams::SettingsStore>,
                models: MemoryModels::new(model.clone())
                    as Arc<dyn dpi_coding_agent::core::agent_session::seams::ModelCatalog>,
                resources: EmptyResources::new()
                    as Arc<dyn dpi_coding_agent::core::agent_session::seams::ResourceProvider>,
                compactor: ScriptedCompactor::new("summary")
                    as Arc<dyn dpi_coding_agent::core::agent_session::seams::Compactor>,
                summarizer: Arc::new(CannedSummarizer)
                    as Arc<dyn dpi_coding_agent::core::agent_session::seams::BranchSummarizer>,
                extensions: ScriptedExtensions::none()
                    as Arc<dyn dpi_coding_agent::core::agent_session::extensions::ExtensionRuntime>,
                builtin_tools: Arc::new(vec![read]),
                prompt_builder: Arc::new(TestPrompt),
                exporter: None,
                bug_reporter: None,
                theme_exists: Arc::new(|_| false),
                cache_warmer: None,
                cwd: cwd.clone(),
                clock: Arc::new(dpi_agent::FrozenClock::at(0.0)),
                scoped_models: Vec::new(),
                initial_active_tool_names: Some(vec!["read".to_owned()]),
                uses_default_tools: false,
                default_tool_modifiers: Vec::new(),
                allowed_tool_names: None,
                excluded_tool_names: None,
                extension_mode: ExtensionMode::Print,
                session_start_reason: dpi_coding_agent::extensions::SessionStartReason::Startup,
                previous_session_file: None,
            },
            dpi_agent::AgentOptions {
                initial_state: dpi_agent::AgentInitialState {
                    model: Some(model.clone()),
                    ..dpi_agent::AgentInitialState::default()
                },
                ..dpi_agent::AgentOptions::default()
            },
        );
        slot.bind(&session.core());

        let tool = session
            .tool_definition("read")
            .expect("read is registered")
            .tool;
        let mut arguments = JsonObject::new();
        arguments.insert("path", JsonValue::from(file.to_string_lossy().into_owned()));
        let result = tool
            .execute(dpi_agent::ToolExecution {
                tool_call_id: "session-read",
                arguments: JsonValue::Object(arguments),
                signal: CancelToken::new(),
                on_update: None,
            })
            .await
            .unwrap_or_else(|failure| panic!("{name}: {}", failure.message));

        let expected_blocks = case["blocks"].as_array().expect("blocks");
        assert_eq!(
            result.content.len(),
            expected_blocks.len(),
            "{name}: the block count"
        );
        for (block, expected) in result.content.iter().zip(expected_blocks) {
            match (block, expected["type"].as_str().expect("a block type")) {
                (UserContentBlock::Text(text), "text") => assert_eq!(
                    text.text,
                    expected["text"].as_str().expect("text"),
                    "{name}: the note"
                ),
                (UserContentBlock::Image(attachment), "image") => {
                    assert_eq!(
                        attachment.mime_type,
                        expected["mimeType"].as_str().expect("mimeType"),
                        "{name}: the attachment's type"
                    );
                    if !expected["dataEqualsInput"]
                        .as_bool()
                        .expect("dataEqualsInput")
                    {
                        assert_eq!(
                            decode_dimensions(&base64_decode(&attachment.data)),
                            (
                                expected["dimensions"]["width"].as_u64().expect("a width") as u32,
                                expected["dimensions"]["height"].as_u64().expect("a height") as u32,
                            ),
                            "{name}: the attachment's dimensions"
                        );
                    }
                }
                _ => panic!("{name}: block kinds differ"),
            }
        }
        let expected_details = json_value(&case["details"]);
        match (&result.details, &expected_details) {
            (None, JsonValue::Null) => {}
            (Some(details), expected @ JsonValue::Object(_)) => {
                assert_eq!(details, expected, "{name}: details")
            }
            _ => panic!("{name}: details presence differs"),
        }
    }

    std::fs::remove_dir_all(&directory).ok();
}
