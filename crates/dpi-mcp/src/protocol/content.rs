// MCP content blocks, and their conversion to the text/image content a model accepts.
//
// Ported from `packages/mcp/src/protocol/content.ts`. A block is a tagged union on `type`, which is
// what the original switches on. A type this version does not know is kept as `Unknown` rather than
// rejected: the original's `default` branch renders `[unsupported MCP content <type>]`, so an
// unknown block must survive parsing and produce the same placeholder.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::js_json::stringify;

/// Annotations a server attaches to content (audience, priority, last modification).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A text resource's contents.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextResourceContents {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(rename = "_meta")]
    pub meta: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A binary resource's contents, base64-encoded.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobResourceContents {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub blob: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(rename = "_meta")]
    pub meta: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The resource an embedded resource block carries: text or binary, told apart by which key the
/// server sent (`"text" in resource` in the original).
#[derive(Clone, Debug, PartialEq)]
pub enum EmbeddedResource {
    Text(TextResourceContents),
    Blob(BlobResourceContents),
}

impl EmbeddedResource {
    pub fn uri(&self) -> &str {
        match self {
            Self::Text(text) => &text.uri,
            Self::Blob(blob) => &blob.uri,
        }
    }

    pub fn mime_type(&self) -> Option<&str> {
        match self {
            Self::Text(text) => text.mime_type.as_deref(),
            Self::Blob(blob) => blob.mime_type.as_deref(),
        }
    }

    /// The contents as JSON, as the server sent them.
    pub fn to_value(&self) -> Value {
        match self {
            Self::Text(text) => serde_json::to_value(text).expect("serializes"),
            Self::Blob(blob) => serde_json::to_value(blob).expect("serializes"),
        }
    }
}

/// One block of a tool result.
#[derive(Clone, Debug, PartialEq)]
pub enum ContentBlock {
    Text {
        text: String,
        annotations: Option<ContentAnnotations>,
        extra: Map<String, Value>,
    },
    Image {
        data: String,
        mime_type: String,
        annotations: Option<ContentAnnotations>,
        extra: Map<String, Value>,
    },
    Audio {
        data: String,
        mime_type: String,
        annotations: Option<ContentAnnotations>,
        extra: Map<String, Value>,
    },
    ResourceLink {
        uri: String,
        name: String,
        title: Option<String>,
        description: Option<String>,
        mime_type: Option<String>,
        size: Option<f64>,
        annotations: Option<ContentAnnotations>,
        extra: Map<String, Value>,
    },
    Resource {
        resource: EmbeddedResource,
        annotations: Option<ContentAnnotations>,
        extra: Map<String, Value>,
    },
    /// A block whose `type` this client does not know. Its `type` string is what the placeholder
    /// text names; the whole object is kept so it can be passed on unchanged.
    Unknown {
        type_name: String,
        raw: Map<String, Value>,
    },
}

impl ContentBlock {
    /// The block's `type`, as the server wrote it.
    pub fn type_name(&self) -> &str {
        match self {
            Self::Text { .. } => "text",
            Self::Image { .. } => "image",
            Self::Audio { .. } => "audio",
            Self::ResourceLink { .. } => "resource_link",
            Self::Resource { .. } => "resource",
            Self::Unknown { type_name, .. } => type_name,
        }
    }

    /// Parse one block from wire JSON. A value that is not an object, or has no `type`, is skipped by
    /// `parse_content_blocks`: the original's `block.type` on a non-object is `undefined`, which
    /// reaches its `default` branch with `undefined` interpolated.
    fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let type_name = object.get("type")?.as_str()?;
        let annotations = object
            .get("annotations")
            .and_then(|value| serde_json::from_value(value.clone()).ok());
        let mut extra = object.clone();
        for key in [
            "type",
            "text",
            "data",
            "mimeType",
            "uri",
            "name",
            "title",
            "description",
            "size",
            "resource",
            "annotations",
        ] {
            extra.remove(key);
        }
        Some(match type_name {
            "text" => Self::Text {
                text: object
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                annotations,
                extra,
            },
            "image" => Self::Image {
                data: object
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                mime_type: object
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                annotations,
                extra,
            },
            "audio" => Self::Audio {
                data: object
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                mime_type: object
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                annotations,
                extra,
            },
            "resource_link" => Self::ResourceLink {
                uri: object
                    .get("uri")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                name: object
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                title: object
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                description: object
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                mime_type: object
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                size: object.get("size").and_then(Value::as_f64),
                annotations,
                extra,
            },
            "resource" => Self::Resource {
                resource: parse_embedded_resource(object.get("resource")),
                annotations,
                extra,
            },
            other => Self::Unknown {
                type_name: other.to_string(),
                raw: object.clone(),
            },
        })
    }

    /// The block as JSON, as the server sent it.
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        match self {
            Self::Text {
                text,
                annotations,
                extra,
            } => {
                object.insert("type".into(), "text".into());
                object.insert("text".into(), text.clone().into());
                put_annotations(&mut object, annotations);
                put_extra(&mut object, extra);
            }
            Self::Image {
                data,
                mime_type,
                annotations,
                extra,
            } => {
                object.insert("type".into(), "image".into());
                object.insert("data".into(), data.clone().into());
                object.insert("mimeType".into(), mime_type.clone().into());
                put_annotations(&mut object, annotations);
                put_extra(&mut object, extra);
            }
            Self::Audio {
                data,
                mime_type,
                annotations,
                extra,
            } => {
                object.insert("type".into(), "audio".into());
                object.insert("data".into(), data.clone().into());
                object.insert("mimeType".into(), mime_type.clone().into());
                put_annotations(&mut object, annotations);
                put_extra(&mut object, extra);
            }
            Self::ResourceLink {
                uri,
                name,
                title,
                description,
                mime_type,
                size,
                annotations,
                extra,
            } => {
                object.insert("type".into(), "resource_link".into());
                object.insert("uri".into(), uri.clone().into());
                object.insert("name".into(), name.clone().into());
                if let Some(title) = title {
                    object.insert("title".into(), title.clone().into());
                }
                if let Some(description) = description {
                    object.insert("description".into(), description.clone().into());
                }
                if let Some(mime_type) = mime_type {
                    object.insert("mimeType".into(), mime_type.clone().into());
                }
                if let Some(size) = size {
                    // `JSON.stringify` writes a whole number without a fraction, which a `f64`
                    // `Value::from` would add.
                    let number = if size.fract() == 0.0 && size.abs() < 9e15 {
                        Value::from(*size as i64)
                    } else {
                        Value::from(*size)
                    };
                    object.insert("size".into(), number);
                }
                put_annotations(&mut object, annotations);
                put_extra(&mut object, extra);
            }
            Self::Resource {
                resource,
                annotations,
                extra,
            } => {
                object.insert("type".into(), "resource".into());
                object.insert("resource".into(), resource.to_value());
                put_annotations(&mut object, annotations);
                put_extra(&mut object, extra);
            }
            Self::Unknown { raw, .. } => return Value::Object(raw.clone()),
        }
        Value::Object(object)
    }
}

fn put_annotations(object: &mut Map<String, Value>, annotations: &Option<ContentAnnotations>) {
    if let Some(annotations) = annotations {
        object.insert(
            "annotations".into(),
            serde_json::to_value(annotations).expect("serializes"),
        );
    }
}

fn put_extra(object: &mut Map<String, Value>, extra: &Map<String, Value>) {
    for (key, value) in extra {
        object.entry(key.clone()).or_insert_with(|| value.clone());
    }
}

/// A resource object as the `resource` key of an embedded block carries it.
///
/// The original tests `"text" in resource`: a resource with both keys is text. A resource with
/// neither is treated as text with an empty body, which is what `resource.text` evaluates to.
fn parse_embedded_resource(value: Option<&Value>) -> EmbeddedResource {
    let object = value.and_then(Value::as_object);
    let uri = object
        .and_then(|object| object.get("uri"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mime_type = object
        .and_then(|object| object.get("mimeType"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let meta = object.and_then(|object| object.get("_meta")).cloned();
    let mut extra = object.cloned().unwrap_or_default();
    for key in ["uri", "mimeType", "text", "blob", "_meta"] {
        extra.remove(key);
    }
    if let Some(text) = object
        .and_then(|object| object.get("text"))
        .and_then(Value::as_str)
    {
        return EmbeddedResource::Text(TextResourceContents {
            uri,
            mime_type,
            text: text.to_string(),
            meta,
            extra,
        });
    }
    let blob = object
        .and_then(|object| object.get("blob"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    EmbeddedResource::Blob(BlobResourceContents {
        uri,
        mime_type,
        blob,
        meta,
        extra,
    })
}

/// Parse a `content` array. Blocks that are not objects with a string `type` are dropped, since
/// nothing downstream could name them; the original keeps them and renders `undefined`.
pub fn parse_content_blocks(value: &Value) -> Vec<ContentBlock> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items.iter().filter_map(ContentBlock::from_value).collect()
}

/// Content in the shape LLM APIs accept: text, and base64 images. Matches the `TextContent` and
/// `ImageContent` types of `@earendil-works/pi-ai`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum LlmContent {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

impl LlmContent {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn image(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self::Image {
            data: data.into(),
            mime_type: mime_type.into(),
        }
    }

    /// The text, for a text block.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            Self::Image { .. } => None,
        }
    }

    /// The content as JSON, in the key order the original's object literals produce.
    pub fn to_value(&self) -> Value {
        match self {
            Self::Text { text } => {
                let mut object = Map::new();
                object.insert("type".into(), "text".into());
                object.insert("text".into(), text.clone().into());
                Value::Object(object)
            }
            Self::Image { data, mime_type } => {
                let mut object = Map::new();
                object.insert("type".into(), "image".into());
                object.insert("data".into(), data.clone().into());
                object.insert("mimeType".into(), mime_type.clone().into());
                Value::Object(object)
            }
        }
    }
}

/// One block as model content: text and images pass through, embedded text resources become text,
/// embedded image resources become images, and everything else becomes a short placeholder.
pub fn block_to_llm_content(block: &ContentBlock) -> LlmContent {
    match block {
        ContentBlock::Text { text, .. } => LlmContent::text(text.clone()),
        ContentBlock::Image {
            data, mime_type, ..
        } => LlmContent::image(data.clone(), mime_type.clone()),
        ContentBlock::Audio { mime_type, .. } => {
            LlmContent::text(format!("[audio {mime_type} omitted]"))
        }
        ContentBlock::ResourceLink { name, uri, .. } => LlmContent::text(format!("{name}: {uri}")),
        ContentBlock::Resource { resource, .. } => match resource {
            EmbeddedResource::Text(text) => LlmContent::text(text.text.clone()),
            EmbeddedResource::Blob(blob) => match &blob.mime_type {
                Some(mime_type) if mime_type.starts_with("image/") => {
                    LlmContent::image(blob.blob.clone(), mime_type.clone())
                }
                other => LlmContent::text(format!(
                    "[binary resource {} ({}) omitted]",
                    blob.uri,
                    other.as_deref().unwrap_or("unknown type")
                )),
            },
        },
        ContentBlock::Unknown { type_name, .. } => {
            LlmContent::text(format!("[unsupported MCP content {type_name}]"))
        }
    }
}

/// Convert a tool result to text and image content for a model.
///
/// A result without content blocks but with `structuredContent` becomes its JSON, since servers
/// should, but do not always, mirror structured results as text. The JSON is `JSON.stringify(value,
/// null, 2)`, so key order and number formatting are JavaScript's.
pub fn to_llm_content(
    content: &[ContentBlock],
    structured_content: Option<&Value>,
) -> Vec<LlmContent> {
    let mut converted: Vec<LlmContent> = content.iter().map(block_to_llm_content).collect();
    if converted.is_empty() {
        if let Some(structured) = structured_content {
            converted.push(LlmContent::text(stringify(structured, Some(2))));
        }
    }
    converted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_block_type_converts_like_the_original() {
        let blocks = parse_content_blocks(&serde_json::json!([
            {"type": "text", "text": "hello", "annotations": {"priority": 1}},
            {"type": "image", "data": "aW1n", "mimeType": "image/png", "_meta": {"x": 1}},
            {"type": "audio", "data": "YXVk", "mimeType": "audio/wav"},
            {"type": "resource_link", "uri": "file:///a.txt", "name": "a.txt"},
            {"type": "resource", "resource": {"uri": "file:///b.txt", "text": "inline"}},
            {"type": "resource", "resource": {"uri": "file:///c.png", "mimeType": "image/png", "blob": "Yw=="}},
            {"type": "resource", "resource": {"uri": "file:///d.bin", "blob": "ZA=="}},
            {"type": "video", "data": "eA=="},
        ]));
        assert_eq!(blocks.len(), 8);
        let converted: Vec<Value> = to_llm_content(&blocks, None)
            .iter()
            .map(LlmContent::to_value)
            .collect();
        assert_eq!(
            Value::Array(converted),
            serde_json::json!([
                {"type": "text", "text": "hello"},
                {"type": "image", "data": "aW1n", "mimeType": "image/png"},
                {"type": "text", "text": "[audio audio/wav omitted]"},
                {"type": "text", "text": "a.txt: file:///a.txt"},
                {"type": "text", "text": "inline"},
                {"type": "image", "data": "Yw==", "mimeType": "image/png"},
                {"type": "text", "text": "[binary resource file:///d.bin (unknown type) omitted]"},
                {"type": "text", "text": "[unsupported MCP content video]"},
            ])
        );
    }

    #[test]
    fn structured_content_falls_back_to_indented_json() {
        let converted = to_llm_content(&[], Some(&serde_json::json!([1, 2])));
        assert_eq!(converted[0].as_text(), Some("[\n  1,\n  2\n]"));
        let null = to_llm_content(&[], Some(&Value::Null));
        assert_eq!(null[0].as_text(), Some("null"));
    }

    #[test]
    fn blocks_round_trip_through_json() {
        let value = serde_json::json!([
            {"type": "text", "text": "hi", "annotations": {"audience": ["user"], "extra": 1}},
            {"type": "resource_link", "uri": "u", "name": "n", "size": 2048},
        ]);
        let blocks = parse_content_blocks(&value);
        let back: Vec<Value> = blocks.iter().map(ContentBlock::to_value).collect();
        assert_eq!(Value::Array(back), value);
    }
}
