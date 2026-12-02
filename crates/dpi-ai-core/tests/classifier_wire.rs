// The classifier context, against the exact JSON the original's own object literal produces.
//
// Run under Node 26 with `node cls.mjs`, the shape in `types.ts` serialises to the literal below.
// The interesting parts are the two JavaScript-keyword member names (`criteria`'s `true`/`false`)
// and that a question keeps its `type` tag when it round-trips.

use dpi_ai_core::ClassifierContext;

const CONTEXT: &str = concat!(
    r#"{"state":{"text":"hello"},"questions":{"#,
    r#""sentiment":{"type":"choice","instructions":"pick","#,
    r#""criteria":{"good":"nice","bad":"awful"}},"#,
    r#""quality":{"type":"score","instructions":"grade","criteria":["a","b"]},"#,
    r#""spam":{"type":"bool","instructions":"is spam","#,
    r#""criteria":{"true":"spam","false":"ham"}}}}"#
);

#[test]
fn a_context_round_trips_byte_for_byte() {
    let context: ClassifierContext = serde_json::from_str(CONTEXT).expect("parses");
    let written = serde_json::to_string(&context).expect("writes");
    assert_eq!(written, CONTEXT);
}

#[test]
fn the_bool_criteria_keys_are_the_javascript_keywords() {
    let context: ClassifierContext = serde_json::from_str(CONTEXT).expect("parses");
    let Some(dpi_ai_core::ClassifierQuestion::Bool(question)) = context.questions.get("spam")
    else {
        panic!("the spam question is a bool");
    };
    assert_eq!(question.criteria.true_label, "spam");
    assert_eq!(question.criteria.false_label, "ham");
}
