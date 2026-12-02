// The image-generation result and its context.
//
// `AssistantImages` is the image counterpart of `AssistantMessage`: same envelope, no streaming
// events and no tool calls. `ImagesContext` holds only input content, because an image API takes a
// prompt rather than a transcript.

use serde::{Deserialize, Serialize};

use crate::content::{ImageContent, TextContent};
use crate::extra::Extra;
use crate::ids::{ImageApi, ProviderId};
use crate::js_number::JsNumber;
use crate::usage::Usage;

/// `ImagesInputContent` / `ImagesOutputContent`: `TextContent | ImageContent`.
///
/// Untagged, as in [`crate::content::AssistantContent`]: the block's own `type` discriminates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ImagesContent {
    /// A text block.
    #[serde(rename = "text")]
    Text(TextContent),
    /// An image block.
    #[serde(rename = "image")]
    Image(ImageContent),
}

impl From<TextContent> for ImagesContent {
    fn from(value: TextContent) -> Self {
        Self::Text(value)
    }
}

impl From<ImageContent> for ImagesContent {
    fn from(value: ImageContent) -> Self {
        Self::Image(value)
    }
}

/// The input of an image request.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagesContext {
    /// The prompt and any reference images.
    pub input: Vec<ImagesContent>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ImagesStopReason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ImagesStopReason {
    /// The images were produced.
    Stop,
    /// The request failed.
    Error,
    /// The caller cancelled.
    Aborted,
}

/// The result of an image request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantImages {
    /// The transport that produced the images.
    pub api: ImageApi,
    /// The provider asked.
    pub provider: ProviderId,
    /// The model id asked for.
    pub model: String,
    /// The produced text and images.
    pub output: Vec<ImagesContent>,
    /// A provider response identifier, when exposed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// Token usage, for services that report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// How the request ended.
    pub stop_reason: ImagesStopReason,
    /// What went wrong, for `error` and `aborted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Unix timestamp in milliseconds.
    pub timestamp: JsNumber,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_result_round_trips() {
        let text = r#"{"api":"openrouter-images","provider":"openrouter","model":"flux","output":[{"type":"image","data":"iVBORw0KGgo=","mimeType":"image/png"}],"stopReason":"stop","timestamp":5}"#;
        let result: AssistantImages = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&result).unwrap(), text);
    }
}
