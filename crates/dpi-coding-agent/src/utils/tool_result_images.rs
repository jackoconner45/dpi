// Normalising the image blocks a tool result carries, ported from `utils/tool-result-images.ts`.
//
// The `read` tool and `@file` attachments run their images through `utils/image-process.ts`, but a
// tool that produces images itself (an extension, an MCP bridge, a screenshot tool) hands back
// arbitrary base64 that goes straight into session history and every later provider request. One
// oversized image makes the provider reject the whole conversation, so images are normalised as they
// enter history - and, unlike `read`, a failure keeps the original block rather than dropping output
// the tool already produced.
//
// Nothing here is pixels: the file decides which blocks change, in which order the replacement and
// its note appear, and when the array is handed back untouched.

use std::borrow::Cow;

use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::model::ModelImageResizeOptions;
use dpi_ai_core::{ImageContent, TextContent};
use dpi_tui::base64::base64_decode;

use crate::utils::image_process::{ProcessImageOptions, ProcessImageResult, process_image};
use crate::utils::image_resize_core::ImageResizeOptions;

/// The blocks a tool result may hold, `ToolResultContent`: a text block or an image block.
pub type ToolResultContent = UserContentBlock;

/// Options a caller may pass, `NormalizeToolResultImagesOptions`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NormalizeToolResultImagesOptions {
    /// Whether oversized images are resized to inline provider limits. Default: true.
    pub auto_resize_images: Option<bool>,
    /// Model-specific resize profile. Uses the conservative built-in defaults when omitted.
    pub resize_options: Option<ModelImageResizeOptions>,
}

/// `normalizeToolResultImages`: the blocks to keep in history.
///
/// The result borrows `content` when nothing changed, which is the original returning the same array
/// so a caller can skip rewriting the message.
#[must_use]
pub fn normalize_tool_result_images<'a>(
    content: &'a [ToolResultContent],
    options: Option<&NormalizeToolResultImagesOptions>,
) -> Cow<'a, [ToolResultContent]> {
    if !content
        .iter()
        .any(|block| matches!(block, ToolResultContent::Image(_)))
    {
        return Cow::Borrowed(content);
    }

    let auto_resize_images = options
        .and_then(|options| options.auto_resize_images)
        .unwrap_or(true);
    let process_options = ProcessImageOptions {
        auto_resize_images: Some(auto_resize_images),
        resize_options: options
            .and_then(|options| options.resize_options.as_ref())
            .map(ImageResizeOptions::from_profile),
    };

    let mut normalized: Vec<ToolResultContent> = Vec::with_capacity(content.len() + 1);
    let mut changed = false;

    for block in content {
        let ToolResultContent::Image(image) = block else {
            normalized.push(block.clone());
            continue;
        };

        let processed = process_image(
            &base64_decode(&image.data),
            &image.mime_type,
            Some(&process_options),
        );
        let ProcessImageResult::Ok {
            data,
            mime_type,
            hints,
        } = processed
        else {
            // Unlike `read`, keep the block: the tool already produced the image and the failure may
            // be an unavailable backend, so passing it through preserves what tools do today.
            normalized.push(block.clone());
            continue;
        };

        if data == image.data && mime_type == image.mime_type && hints.is_empty() {
            normalized.push(block.clone());
            continue;
        }

        normalized.push(ToolResultContent::Image(ImageContent::new(data, mime_type)));
        if !hints.is_empty() {
            normalized.push(ToolResultContent::Text(TextContent::new(hints.join("\n"))));
        }
        changed = true;
    }

    if changed {
        Cow::Owned(normalized)
    } else {
        Cow::Borrowed(content)
    }
}
