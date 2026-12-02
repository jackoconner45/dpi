// The one item of script output an execution produced, in the order it was produced.
//
// `text()` and `console.*` append text items (`console` marks the latter), `image()` appends an
// image item whose `data` is base64. The host keeps every item until the script ends, so the
// prelude (not the host) enforces the output limits; see `MAX_OUTPUT_CHARS`.

use serde::{Deserialize, Serialize};

/// One item of the script's output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum OutputItem {
    /// A `text()` call, or a `console.*` call when `console` is set.
    Text {
        /// The rendered text.
        text: String,
        /// Set for `console.*`, absent for `text()`.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        console: bool,
    },
    /// An `image()` call. `data` is base64 without the `data:` URI prefix.
    Image {
        /// Base64 image data.
        data: String,
        /// The MIME type detected from the data's signature.
        mime_type: String,
    },
}

impl OutputItem {
    /// A `text()` item.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            console: false,
        }
    }

    /// A `console.*` item.
    pub fn console(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            console: true,
        }
    }

    /// An `image()` item.
    pub fn image(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self::Image {
            data: data.into(),
            mime_type: mime_type.into(),
        }
    }

    /// The characters this item counts against the output limit: text length, or base64 length.
    pub fn char_len(&self) -> usize {
        match self {
            Self::Text { text, .. } => text.chars().count(),
            Self::Image { data, .. } => data.chars().count(),
        }
    }

    /// The model-facing content item, dropping the `console` marker.
    pub fn content(&self) -> ContentItem {
        match self {
            Self::Text { text, .. } => ContentItem::Text { text: text.clone() },
            Self::Image { data, mime_type } => ContentItem::Image {
                data: data.clone(),
                mime_type: mime_type.clone(),
            },
        }
    }
}

/// A content block in the shape model APIs accept, which is what a caller forwards.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ContentItem {
    /// A text block.
    Text {
        /// The text.
        text: String,
    },
    /// An image block; `data` is base64.
    Image {
        /// Base64 image data.
        data: String,
        /// The image's MIME type.
        mime_type: String,
    },
}

/// How a recorded tool call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CallStatus {
    /// The tool returned a value.
    Ok,
    /// The tool threw.
    Error,
    /// The call was still running when the script ended; its signal was aborted.
    Cancelled,
}

/// One tool call the script made, with its outcome. Globals are not recorded.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallRecord {
    /// The tool's registered name.
    pub name: String,
    /// How the call ended.
    pub status: CallStatus,
    /// Wall-clock milliseconds the tool ran, or ran until the script ended.
    pub duration_ms: f64,
}

/// The keys the script changed with `store()`.
///
/// The sandbox persists nothing itself: a successful execution reports the changes, and the caller
/// decides whether to keep them.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct StoreWrites {
    /// Keys set to a JSON value.
    pub set: std::collections::BTreeMap<String, serde_json::Value>,
    /// Keys deleted by storing `undefined`.
    pub delete: Vec<String>,
}
