// The pi-decision request body, against the bytes the original sent.
//
// Measured by running `api/pi-decision.ts` against a recording `fetch` with the model and context
// below, `sessionId: "s9"`:
//
//   URL  https://gw.example/v1/decision          (the base's trailing slash is dropped)
//   {"model":"cls-1","context":{"state":{"text":"hello"},"questions":{...}},
//    "options":{"sessionId":"s9"}}

use dpi_ai::dpi_decision::{request_body, request_url};
use dpi_ai_core::ClassifierContext;
use dpi_ai_core::ClassifierModel;

const MODEL: &str = r#"{"type":"classifier","id":"cls-1","name":"C","api":"pi-decision",
    "provider":"dpi","baseUrl":"https://gw.example/v1/","input":["text","image"],
    "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0.2},
    "contextWindow":8000}"#;

const CONTEXT: &str = r#"{"state":{"text":"hello"},"questions":{
    "sentiment":{"type":"choice","instructions":"pick","criteria":{"good":"nice","bad":"awful"}},
    "quality":{"type":"score","instructions":"grade","criteria":["a","b","c"]},
    "spam":{"type":"bool","instructions":"is spam","criteria":{"true":"spam","false":"ham"}}}}"#;

const EXPECTED_BODY: &str = concat!(
    r#"{"model":"cls-1","context":{"state":{"text":"hello"},"questions":{"#,
    r#""sentiment":{"type":"choice","instructions":"pick","#,
    r#""criteria":{"good":"nice","bad":"awful"}},"#,
    r#""quality":{"type":"score","instructions":"grade","criteria":["a","b","c"]},"#,
    r#""spam":{"type":"bool","instructions":"is spam","#,
    r#""criteria":{"true":"spam","false":"ham"}}}},"#,
    r#""options":{"sessionId":"s9"}}"#
);

fn model() -> ClassifierModel {
    serde_json::from_str(MODEL).expect("model parses")
}

fn context() -> ClassifierContext {
    serde_json::from_str(CONTEXT).expect("context parses")
}

#[test]
fn the_body_matches_the_recorded_bytes() {
    let body = request_body(&model(), &context(), Some("s9"));
    let text = dpi_ai_core::json::JsonValue::Object(body).to_json_text();
    assert_eq!(text, EXPECTED_BODY);
}

#[test]
fn the_url_drops_the_base_trailing_slash() {
    assert_eq!(
        request_url(&model().base_url),
        "https://gw.example/v1/decision"
    );
}
