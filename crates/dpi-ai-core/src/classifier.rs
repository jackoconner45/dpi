// The classifier protocol types: `ClassifierContext`, `ClassifierQuestion`, `ClassifierAnswer`,
// `ClassifierResult` and their option/result companions in `types.ts`.
//
// A classifier request is one POST of `{model, context, options?}` and a 200 response is a complete
// `{answers, usage?, responseId?}` object: there is no streaming, so a result is always whole. The
// question union is tagged by `type`, and so is the answer union, which is why both are Rust enums
// with a `type` discriminator rather than three optional fields each.

use serde::{Deserialize, Serialize};

use crate::extra::Extra;
use crate::ids::{ClassifierApi, ProviderId};
use crate::js_number::JsNumber;
use crate::json::{JsonObject, OrderedMap};
use crate::options::ProviderRequestOptions;
use crate::usage::Usage;

/// `pi-decision`.
pub const CLASSIFIER_API_PI_DECISION: &str = "pi-decision";
/// `openai-decisions`.
pub const CLASSIFIER_API_OPENAI_DECISIONS: &str = "openai-decisions";
/// `llama-cpp-classify`.
pub const CLASSIFIER_API_LLAMA_CPP: &str = "llama-cpp-classify";

/// `ClassifierChoiceQuestion`: pick one criterion key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierChoiceQuestion {
    /// The instruction given to the classifier.
    pub instructions: String,
    /// The allowed outcome keys and what each means.
    pub criteria: OrderedMap<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ClassifierScoreQuestion`: score against one list of criteria.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierScoreQuestion {
    /// The instruction given to the classifier.
    pub instructions: String,
    /// The criteria the score is about.
    pub criteria: Vec<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ClassifierBoolQuestion`: the two sides of a yes/no.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierBoolQuestion {
    /// The instruction given to the classifier.
    pub instructions: String,
    /// What `true` and `false` each mean.
    pub criteria: ClassifierBoolCriteria,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ClassifierBoolQuestion.criteria`: the two named sides.
///
/// The member names are the JavaScript keywords `true` and `false`, so they need explicit renames:
/// `camelCase` cannot produce them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClassifierBoolCriteria {
    /// What `true` means.
    #[serde(rename = "true")]
    pub true_label: String,
    /// What `false` means.
    #[serde(rename = "false")]
    pub false_label: String,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ClassifierQuestion`: a tagged union on `type`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ClassifierQuestion {
    /// `choice`.
    Choice(ClassifierChoiceQuestion),
    /// `score`.
    Score(ClassifierScoreQuestion),
    /// `bool`.
    #[serde(rename = "bool")]
    Bool(ClassifierBoolQuestion),
}

/// `ClassifierContext`: what is judged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierContext {
    /// The state handed to the classifier.
    pub state: JsonObject,
    /// Images judged with `state`. Only a model whose `input` includes `image` accepts them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<ClassifierImage>>,
    /// The questions, keyed by the name the answer comes back under.
    pub questions: OrderedMap<ClassifierQuestion>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// An image handed to a classifier: the `ImageContent` shape.
///
/// Kept structural rather than referencing the message content type, because a classifier request
/// carries images outside any message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierImage {
    /// `"image"`.
    #[serde(rename = "type")]
    pub block_type: String,
    /// The base64 payload.
    pub data: String,
    /// The media type. The wire name is `mimeType`, so `camelCase` alone would write
    /// `mediaType`, which an image block does not accept.
    #[serde(rename = "mimeType")]
    pub media_type: String,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `DpiDecisionOptions`: the classifier request options plus a session id.
///
/// `ClassifierOptions` itself is `ProviderRequestOptions<ClassifierModel>` plus `temperature`, so
/// this is the whole option set for this adapter.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DpiDecisionOptions {
    /// Authentication and transport data.
    #[serde(flatten)]
    pub request: ProviderRequestOptions,
    /// Divides the answer logits before normalisation. Unused by this adapter, which sends no
    /// logits, but part of the shared option set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Optional session identifier for gateway correlation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// `ClassifierChoiceAnswer`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierChoiceAnswer {
    /// The chosen key.
    pub choice: String,
    /// The distribution over the criteria keys.
    pub probabilities: OrderedMap<JsNumber>,
    /// The chosen key's probability.
    pub confidence: JsNumber,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ClassifierScoreAnswer`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierScoreAnswer {
    /// The score.
    pub score: JsNumber,
    /// How sure the classifier is.
    pub confidence: JsNumber,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ClassifierBoolAnswer`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierBoolAnswer {
    /// The probability that the answer is `true`.
    pub probability: JsNumber,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ClassifierAnswer`: a tagged union on `type`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ClassifierAnswer {
    /// `choice`.
    Choice(ClassifierChoiceAnswer),
    /// `score`.
    Score(ClassifierScoreAnswer),
    /// `bool`.
    #[serde(rename = "bool")]
    Bool(ClassifierBoolAnswer),
}

/// `ClassifierStopReason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClassifierStopReason {
    /// The classifier answered.
    Stop,
    /// The request failed.
    Error,
    /// The caller cancelled.
    Aborted,
}

/// `ClassifierResult`: one whole answer set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierResult {
    /// The transport that answered.
    pub api: ClassifierApi,
    /// The provider asked.
    pub provider: ProviderId,
    /// The model asked.
    pub model: String,
    /// The answers, keyed as the questions were.
    pub answers: OrderedMap<ClassifierAnswer>,
    /// Token usage and its cost, when the service reports counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// The provider's own response identifier, when it reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// How the call ended.
    pub stop_reason: ClassifierStopReason,
    /// The failure, when `stop_reason` is `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// When the result was produced, in Unix milliseconds.
    pub timestamp: JsNumber,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_round_trips_through_its_tag() {
        let text = r#"{"type":"score","instructions":"grade it","criteria":["a","b"]}"#;
        let question: ClassifierQuestion = serde_json::from_str(text).expect("parses");
        let ClassifierQuestion::Score(score) = &question else {
            panic!("a score question");
        };
        assert_eq!(score.criteria, vec!["a".to_string(), "b".to_string()]);
        let written = serde_json::to_string(&question).expect("writes");
        assert!(
            written.contains(r#""type":"score""#),
            "keeps its tag: {written}"
        );
    }

    #[test]
    fn a_bool_answer_reads_its_probability() {
        let text = r#"{"type":"bool","probability":0.25}"#;
        let answer: ClassifierAnswer = serde_json::from_str(text).expect("parses");
        let ClassifierAnswer::Bool(bool_answer) = &answer else {
            panic!("a bool answer");
        };
        assert_eq!(bool_answer.probability.get(), 0.25);
    }

    #[test]
    fn a_result_writes_its_camel_case_members_and_omits_absent_ones() {
        let text = r#"{"api":"pi-decision","provider":"p","model":"m","answers":{},
            "stopReason":"stop","timestamp":1700000000000}"#;
        let result: ClassifierResult = serde_json::from_str(text).expect("parses");
        assert_eq!(result.stop_reason, ClassifierStopReason::Stop);
        let written = serde_json::to_string(&result).expect("writes");
        assert!(written.contains(r#""stopReason":"stop""#), "{written}");
        assert!(
            !written.contains("usage"),
            "absent usage is omitted: {written}"
        );
        assert!(
            !written.contains("errorMessage"),
            "absent error is omitted: {written}"
        );
    }
}
