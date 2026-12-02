// Reading message content as text: what a prompt is, once its blocks are joined.
//
// `utils/text.ts`. Every function here is a rendering rule the model reads, so the separators are
// part of the contract: `contentText` joins text blocks with `"\n"`, and the prompt renderings join
// their parts with a blank line.
//
// The module also carries [`owned_slice`], which exists for a JavaScript engine reason (a V8 slice
// keeps the whole source string alive). Rust has no such representation, so the port is the slice
// itself and the function is kept only because the callers' bounds arithmetic is part of what the
// oracle records.

use crate::message::SystemContent;

/// One block of content as text.
///
/// The original's `Content` union is four block types, of which only `text` contributes. A block
/// that carries no text (an image) is skipped rather than rendered, which is why the variants here
/// are the two shapes rather than the four block structs.
#[derive(Clone, Debug, PartialEq)]
pub enum ContentBlock {
    /// A text block's text.
    Text(String),
    /// Any other block: present for its position, but it contributes no text.
    Other,
}

/// Extract and join the text of message content, `contentText`.
///
/// A plain string content is itself; blocks are filtered to their text and joined with `separator`,
/// which the original defaults to `"\n"`.
#[must_use]
pub fn content_text_separated(content: &[ContentBlock], separator: &str) -> String {
    let mut out = String::new();
    let mut first = true;
    for block in content {
        let ContentBlock::Text(text) = block else {
            continue;
        };
        if !first {
            out.push_str(separator);
        }
        out.push_str(text);
        first = false;
    }
    out
}

/// Extract and join the text of message content with the original's default separator, `"\n"`.
#[must_use]
pub fn content_text(content: &[ContentBlock]) -> String {
    content_text_separated(content, "\n")
}

/// The text of a system message's `content`, which is `string | TextContent[]`.
///
/// The string form is returned as it stands; the block form goes through [`content_text`], exactly
/// as the original's `typeof content === "string"` check does.
#[must_use]
pub fn system_content_text(content: &SystemContent) -> String {
    match content {
        SystemContent::Text(text) => text.clone(),
        SystemContent::Blocks(blocks) => {
            let blocks: Vec<ContentBlock> = blocks
                .iter()
                .map(|block| ContentBlock::Text(block.text.clone()))
                .collect();
            content_text(&blocks)
        }
    }
}

/// Render a system message as a complete prompt: its content, then its sections, `getSystemMessageText`.
///
/// Empty parts are dropped and the rest joined with a blank line, so a message with no content and
/// no sections renders as an empty string rather than as a separator.
#[must_use]
pub fn system_message_text(message: &crate::message::SystemMessage) -> String {
    let mut parts = vec![system_content_text(&message.content)];
    if let Some(sections) = &message.sections {
        // `Object.values`: JavaScript property order, not insertion order.
        for (_, value) in sections.iter_in_property_order() {
            if let Some(text) = value {
                parts.push(text.clone());
            }
        }
    }
    parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<String>>()
        .join("\n\n")
}

/// Render a later system message for APIs that accept system messages mid-conversation,
/// `renderSystemMessageUpdate`.
///
/// Section changes are framed by name so the model can relate them to the leading prompt. The
/// framing is request-time only and may change between versions, so it is reproduced verbatim rather
/// than paraphrased.
#[must_use]
pub fn render_system_message_update(message: &crate::message::SystemMessage) -> String {
    let mut parts: Vec<String> = Vec::new();
    let text = system_content_text(&message.content);
    if !text.is_empty() {
        parts.push(text);
    }
    if let Some(sections) = &message.sections {
        for (name, value) in sections.iter_in_property_order() {
            parts.push(match value {
                Some(value) => format!("Updated system prompt section \"{name}\":\n\n{value}"),
                None => format!("Removed system prompt section \"{name}\"."),
            });
        }
    }
    parts.join("\n\n")
}

/// `text.slice(start, end)` as a string of its own, `ownedSlice`.
///
/// The original appends a character and slices it off again so V8 copies the slice instead of
/// keeping the whole source string alive. Rust's `str` slice has no such representation, so this is
/// the slice, with the same bounds behaviour: a `start` past the end yields an empty string, and an
/// `end` past the end is the end of the text.
///
/// The bounds are **UTF-16 code units**, as JavaScript's are, not bytes or `char`s: a boundary that
/// splits a surrogate pair would leave a lone surrogate, which a Rust `String` cannot hold, so that
/// half becomes U+FFFD. Only a caller slicing through an astral character sees that, and the
/// alternative - `char` indices - would give a different answer for every astral character before
/// the boundary.
#[must_use]
pub fn owned_slice(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let start = start.min(units.len());
    let end = end.min(units.len()).max(start);
    String::from_utf16_lossy(&units[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{SystemMessage, SystemRole};

    fn system(content: SystemContent, sections: Option<&[(&str, Option<&str>)]>) -> SystemMessage {
        SystemMessage {
            role: SystemRole::System,
            content,
            sections: sections.map(|entries| {
                entries
                    .iter()
                    .map(|(name, value)| (*name, value.map(str::to_string)))
                    .collect()
            }),
            tools_added: None,
            tools_removed: None,
            timestamp: crate::JsNumber::new(0.0),
            extra: crate::Extra::new(),
        }
    }

    #[test]
    fn non_text_blocks_contribute_nothing() {
        let blocks = [
            ContentBlock::Text("a".to_string()),
            ContentBlock::Other,
            ContentBlock::Text("b".to_string()),
        ];
        assert_eq!(content_text(&blocks), "a\nb");
        assert_eq!(content_text(&[]), "");
    }

    #[test]
    fn a_system_prompt_is_content_then_sections_with_null_removed() {
        let message = system(
            SystemContent::Text("base".to_string()),
            Some(&[("rules", Some("be brief")), ("gone", None)]),
        );
        assert_eq!(system_message_text(&message), "base\n\nbe brief");
        assert_eq!(
            render_system_message_update(&message),
            "base\n\nUpdated system prompt section \"rules\":\n\nbe brief\n\nRemoved system prompt section \"gone\"."
        );
    }

    #[test]
    fn sections_render_in_javascript_property_order() {
        let mut sections = crate::json::OrderedMap::new();
        sections.insert("b", Some("1".to_string()));
        sections.insert("2", Some("2".to_string()));
        sections.insert("a", Some("3".to_string()));
        let message = SystemMessage {
            role: SystemRole::System,
            content: SystemContent::Text(String::new()),
            sections: Some(sections),
            tools_added: None,
            tools_removed: None,
            timestamp: crate::JsNumber::new(0.0),
            extra: crate::Extra::new(),
        };
        assert_eq!(system_message_text(&message), "2\n\n1\n\n3");
    }

    #[test]
    fn an_empty_message_renders_as_an_empty_string() {
        let message = system(
            SystemContent::Text(String::new()),
            Some(&[("blank", Some(""))]),
        );
        assert_eq!(system_message_text(&message), "");
    }

    #[test]
    fn an_owned_slice_clamps_both_bounds() {
        assert_eq!(owned_slice("hello", 0, 5), "hello");
        assert_eq!(owned_slice("hello", 6, 9), "");
        assert_eq!(owned_slice("hello", 2, 99), "llo");
        assert_eq!(owned_slice("hello", 3, 2), "");
    }
}
