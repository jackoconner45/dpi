// The model-facing content of an MCP result as pi's coding agent shows it, from `model-content.ts`.
//
// Text and images pass through, embedded text resources become text, binary resources are saved
// where the model can read them, and resource links name the tool that reads them. What matters for
// fidelity is the wording of each placeholder, the byte-size formatting, and which MIME types count
// as text: servers put instructions in those strings, and applications assert on them.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::error::McpError;
use crate::js_number::to_fixed;
use crate::output_limit::McpOutputSaver;
use crate::protocol::content::{
    ContentBlock, EmbeddedResource, LlmContent, block_to_llm_content, to_llm_content,
};

/// How [`to_mcp_model_content`] handles what the model cannot read inline.
#[derive(Default)]
pub struct McpModelContentOptions<'a> {
    /// Saves binary resources other than images where the model can read them. Without it they are
    /// left out.
    pub save_output: Option<&'a dyn McpOutputSaver>,
    /// The tool that reads the server's resources, which resource links then name.
    pub read_resource_tool: Option<&'a str>,
}

/// Model-facing content of `server`'s result, before the output limit. A result without content
/// blocks becomes its structured content as JSON, as in [`to_llm_content`].
pub async fn to_mcp_model_content(
    server: &str,
    content: &[ContentBlock],
    structured_content: Option<&serde_json::Value>,
    options: &McpModelContentOptions<'_>,
) -> Vec<LlmContent> {
    if content.is_empty() {
        return to_llm_content(content, structured_content);
    }
    let mut converted = Vec::with_capacity(content.len());
    for block in content {
        converted.extend(block_to_content(server, block, options).await);
    }
    converted
}

/// Model-facing content of one block of `server`'s result.
async fn block_to_content(
    server: &str,
    block: &ContentBlock,
    options: &McpModelContentOptions<'_>,
) -> Vec<LlmContent> {
    if let ContentBlock::ResourceLink {
        uri,
        name,
        title,
        description,
        mime_type,
        size,
        ..
    } = block
    {
        let mut details: Vec<String> = Vec::new();
        if let Some(mime_type) = mime_type {
            details.push(mime_type.clone());
        }
        if let Some(size) = size {
            details.push(format_size(*size));
        }
        let read = match options.read_resource_tool {
            Some(tool) => format!(r#". Read it with {tool} (server "{server}")"#),
            None => String::new(),
        };
        let description = match description {
            Some(description) if !description.is_empty() => format!(": {description}"),
            _ => String::new(),
        };
        let details = if details.is_empty() {
            String::new()
        } else {
            format!(" ({})", details.join(", "))
        };
        let title = title.as_deref().unwrap_or(name);
        return vec![LlmContent::text(format!(
            "[Resource {uri} \"{title}\"{details}{description}{read}]"
        ))];
    }
    if let ContentBlock::Resource {
        resource: EmbeddedResource::Blob(blob),
        ..
    } = block
    {
        let is_image = blob
            .mime_type
            .as_deref()
            .is_some_and(|mime_type| mime_type.starts_with("image/"));
        if !is_image {
            let data = BASE64.decode(blob.blob.as_bytes()).unwrap_or_default();
            if is_text_mime_type(blob.mime_type.as_deref()) {
                // `data.toString("utf8")`: invalid sequences become U+FFFD, as Buffer does.
                return vec![LlmContent::text(
                    String::from_utf8_lossy(&data).into_owned(),
                )];
            }
            let Some(saver) = options.save_output else {
                return vec![block_to_llm_content(block)];
            };
            let kind = format!(
                "{}, {}",
                blob.mime_type.as_deref().unwrap_or("unknown type"),
                format_size(data.len() as f64)
            );
            return match saver
                .save(
                    crate::output_limit::SavedData::Bytes(&data),
                    &extension_of(&blob.uri),
                )
                .await
            {
                Ok(path) => vec![LlmContent::text(format!(
                    "[Binary resource {} ({kind}) saved to {path}]",
                    blob.uri
                ))],
                Err(error) => vec![LlmContent::text(format!(
                    "[Binary resource {} ({kind}) could not be saved: {error}]",
                    blob.uri
                ))],
            };
        }
    }
    vec![block_to_llm_content(block)]
}

/// A byte count as dpi's coding agent shows sizes: `512B`, `2.0KB`, `1.5MB`.
pub fn format_size(bytes: f64) -> String {
    if bytes < 1024.0 {
        return format!("{}B", crate::js_json::js_number_to_string(bytes));
    }
    if bytes < 1024.0 * 1024.0 {
        return format!("{}KB", to_fixed(bytes / 1024.0, 1));
    }
    format!("{}MB", to_fixed(bytes / (1024.0 * 1024.0), 1))
}

/// Blobs of these types are shown as text: `text/*`, JSON (with or without a `+json` suffix), and
/// `+xml`. Parameters after a `;` are ignored, as `mimeType.split(";", 1)[0].trim()` does.
pub fn is_text_mime_type(mime_type: Option<&str>) -> bool {
    let Some(mime_type) = mime_type else {
        return false;
    };
    let base = mime_type
        .split_once(';')
        .map_or(mime_type, |(base, _)| base);
    let base = crate::js_string::trim(base).to_lowercase();
    base.starts_with("text/")
        || base == "application/json"
        || base.ends_with("+json")
        || base.ends_with("+xml")
}

/// File extension for a saved binary resource: the one its URI ends in, else `.bin`.
///
/// `\.[A-Za-z0-9]{1,8}$` against the URI's pathname: an absolute URL contributes only its path, so
/// `file:///r/report.pdf` yields `.pdf` and a query string cannot supply the extension.
pub fn extension_of(uri: &str) -> String {
    let path = match url::Url::parse(uri) {
        Ok(parsed) => parsed.path().to_string(),
        Err(_) => uri.to_string(),
    };
    match trailing_extension(&path) {
        Some(extension) => extension,
        None => ".bin".to_string(),
    }
}

/// The trailing `.` plus one to eight ASCII alphanumerics, if the text ends with one.
fn trailing_extension(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut length = 0;
    while length < bytes.len() && length < 9 {
        let byte = bytes[bytes.len() - 1 - length];
        if byte == b'.' {
            if length == 0 {
                return None;
            }
            let start = bytes.len() - length - 1;
            return Some(path[start..].to_string());
        }
        if !byte.is_ascii_alphanumeric() {
            return None;
        }
        length += 1;
    }
    None
}

/// Make the `McpError` import meaningful to `rustdoc`'s unused check while keeping the trait object
/// signatures above readable.
#[allow(dead_code)]
fn error_is_send_sync(_: &McpError) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_use_binary_units_with_one_decimal() {
        assert_eq!(format_size(512.0), "512B");
        assert_eq!(format_size(4.0), "4B");
        assert_eq!(format_size(1024.0), "1.0KB");
        assert_eq!(format_size(2048.0), "2.0KB");
        assert_eq!(format_size(1536.0), "1.5KB");
        assert_eq!(format_size(1024.0 * 1024.0), "1.0MB");
        assert_eq!(format_size(1024.0 * 1024.0 * 1.5), "1.5MB");
    }

    #[test]
    fn text_mime_types_include_json_and_xml_suffixes() {
        assert!(is_text_mime_type(Some("text/plain")));
        assert!(is_text_mime_type(Some("text/markdown; charset=utf-8")));
        assert!(is_text_mime_type(Some("application/json")));
        assert!(is_text_mime_type(Some("application/ld+json")));
        assert!(is_text_mime_type(Some("image/svg+xml")));
        assert!(is_text_mime_type(Some(" TEXT/PLAIN ")));
        assert!(!is_text_mime_type(Some("application/pdf")));
        assert!(!is_text_mime_type(Some("image/png")));
        assert!(!is_text_mime_type(None));
    }

    #[test]
    fn extensions_come_from_the_path_not_the_query() {
        assert_eq!(extension_of("file:///r/report.pdf"), ".pdf");
        assert_eq!(extension_of("docs://raw"), ".bin");
        assert_eq!(extension_of("file:///a.tar.gz"), ".gz");
        assert_eq!(extension_of("https://x/a?v=1.2.3"), ".bin");
        assert_eq!(extension_of("file:///a.verylongextension"), ".bin");
        assert_eq!(extension_of("file:///a."), ".bin");
    }
}
