// The System One wire bodies, against the fixture recorded from the original.
//
// `tests/fixtures/system_one.json` was produced by driving the real `classifySystemOne` through a
// transport with a scripted `fetch`, for a state `{"text":"hi"}` and the three image modes. The
// bodies are compared as text, because member order is part of the contract: `state`, then
// `questions`, then whichever image field the mode uses.
//
// The recorded cases also pin the two places images go, which is easy to get backwards:
//   * `assets` and `state-image-urls` **prepend to the state**, wrapping it in a list;
//   * `images` is a sibling field and leaves the state as an object.

use dpi_ai::system_one::{ImageInput, add_images, body_of, parse_answers, wire_request};
use dpi_ai_core::json::JsonValue;
use dpi_ai_core::{ClassifierAnswer, ClassifierContext, ClassifierImage};

fn fixture() -> serde_json::Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/system_one.json"
    );
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

fn context(questions: &str) -> ClassifierContext {
    let text = format!(r#"{{"state":{{"text":"hi"}},"questions":{questions}}}"#);
    serde_json::from_str(&text).expect("context parses")
}

const ALL_QUESTIONS: &str = r#"{
    "sentiment":{"type":"choice","instructions":"pick","criteria":{"good":"n","bad":"m"}},
    "quality":{"type":"score","instructions":"grade","criteria":["low","high"]},
    "spam":{"type":"bool","instructions":"is spam","criteria":{"true":"t","false":"f"}}}"#;

fn image(data: &str, media_type: &str) -> ClassifierImage {
    ClassifierImage {
        block_type: "image".to_string(),
        data: data.to_string(),
        media_type: media_type.to_string(),
        extra: Default::default(),
    }
}

/// Builds the recorded body for one case, or `None` when the case ends in a refusal.
fn body_for(case: &str, images: Vec<ClassifierImage>, mode: ImageInput) -> Option<String> {
    let questions = if case == "opt_in_header" {
        r#"{"spam":{"type":"bool","instructions":"is spam","criteria":{"true":"t","false":"f"}}}"#
    } else {
        ALL_QUESTIONS
    };
    let mut parsed = context(questions);
    // `opt_in_header` used an empty state.
    if case == "opt_in_header" {
        parsed.state = dpi_ai_core::json::JsonObject::new();
    }
    let mut request = wire_request(&parsed);
    if !images.is_empty() {
        add_images("@cf/cloudflare/clef", mode, &images, &mut request).expect("accepts");
    }
    Some(JsonValue::Object(body_of(&request)).to_json_text())
}

#[test]
fn every_recorded_body_matches() {
    let recorded = fixture();
    /// One recorded case: its fixture key, its images as `(data, media type)`, and the image mode.
    type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], ImageInput);
    let cases: &[Case<'_>] = &[
        ("no_images", &[], ImageInput::Assets),
        (
            "assets",
            &[("QUJD", "image/png"), ("R0hJ", "image/jpeg")],
            ImageInput::Assets,
        ),
        (
            "images_mode",
            &[("QUJD", "image/png"), ("REVG", "image/webp")],
            ImageInput::Images,
        ),
        (
            "state_image_urls",
            &[("QUJD", "image/png")],
            ImageInput::StateImageUrls,
        ),
        (
            "opt_in_header",
            &[("QUJD", "image/png")],
            ImageInput::Images,
        ),
    ];
    for (name, images, mode) in cases {
        let images: Vec<ClassifierImage> = images
            .iter()
            .map(|(data, media_type)| image(data, media_type))
            .collect();
        let built = body_for(name, images, *mode).expect("builds");
        // The recorded body is the transport envelope: `{model, input}` around this request.
        let recorded_body = recorded[name]["body"]
            .as_str()
            .unwrap_or_else(|| panic!("body for {name}"));
        let envelope: JsonValue = JsonValue::parse(recorded_body).expect("parses");
        let recorded_inner = envelope
            .get("input")
            .unwrap_or_else(|| panic!("input for {name}"));
        assert_eq!(
            built,
            recorded_inner.to_json_text(),
            "case {name} differs from the record"
        );
    }
}

/// The answer side of the same fixture, in both directions: the wire says `noul`, the public shape
/// says `bool`, and the port must produce exactly the public shape the original returned.
///
/// This test first compared against the fixture's `answers` as if it were the wire body, which was
/// wrong: `answers` is `classifySystemOne`'s *output*, already translated. The fixture now records
/// `wireAnswers` (what the scripted `fetch` replied with) separately, so the mapping is tested from
/// the input side too.
#[test]
fn the_wire_answers_map_to_the_public_shape() {
    let recorded = fixture();
    let wire = JsonValue::parse(
        &serde_json::to_string(&recorded["no_images"]["wireAnswers"]).expect("serialises"),
    )
    .expect("parses");
    // The wire really does call it `noul`; if this ever stops being true the mapping is untested.
    assert_eq!(
        wire.get("spam")
            .and_then(|spam| spam.get("type"))
            .and_then(JsonValue::as_str),
        Some("noul")
    );

    let parsed = parse_answers(Some(&wire), &context(ALL_QUESTIONS)).expect("parses");
    let public = JsonValue::parse(
        &serde_json::to_string(&recorded["no_images"]["answers"]).expect("serialises"),
    )
    .expect("parses");
    // Compare the whole answer set, member for member, against what the original returned.
    for id in ["sentiment", "quality", "spam"] {
        let built = parsed
            .get(id)
            .unwrap_or_else(|| panic!("the port answered {id}"));
        let expected = public
            .get(id)
            .unwrap_or_else(|| panic!("the original answered {id}"));
        assert_eq!(
            JsonValue::from(serde_json::to_value(built).expect("serialises")).to_json_text(),
            expected.to_json_text(),
            "answer {id} differs from the record"
        );
    }
    let Some(ClassifierAnswer::Bool(answer)) = parsed.get("spam") else {
        panic!("spam parsed as a bool");
    };
    assert_eq!(answer.probability.get(), 0.25);
}
