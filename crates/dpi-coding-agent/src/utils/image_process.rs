// The inline-image pipeline a read or an attachment runs through, ported from
// `utils/image-process.ts`.
//
// It decides three things in the original's order: whether the claimed MIME type is one a provider
// accepts (normalising `image/jpg` and `image/jpeg; charset=...`), what to do when it is not
// (convert through `utils/image-convert.ts` and tell the model), and whether the result has to be
// resized (`utils/image-resize.ts`) and how to describe what changed. The two failure messages are
// the original's, verbatim: a caller shows them to the model in place of the image.
//
// `async` in the original because the image backend is a dynamic `import()`; every step here is a
// plain call.

use crate::utils::image_convert::convert_image_bytes_to_png;
use crate::utils::image_resize::{format_dimension_note, resize_image};
use crate::utils::image_resize_core::ImageResizeOptions;

/// The message a caller shows in place of an image it could not convert.
const CONVERT_FAILED: &str =
    "[Image omitted: could not be converted to a supported inline image format.]";

/// The message a caller shows in place of an image it could not resize under the limit.
const RESIZE_FAILED: &str =
    "[Image omitted: could not be resized below the inline image size limit.]";

/// Options a caller may pass, `ProcessImageOptions`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProcessImageOptions {
    /// Whether to resize images to inline provider limits. Default: true.
    pub auto_resize_images: Option<bool>,
    /// Resize overrides. Uses [`ImageResizeOptions`] defaults when omitted or when a field is.
    pub resize_options: Option<ImageResizeOptions>,
}

/// What `processImage` decided, `ProcessImageResult`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessImageResult {
    /// The image to attach, with the notes the model should see.
    Ok {
        /// Base64 of the bytes to attach.
        data: String,
        /// The MIME type of those bytes.
        mime_type: String,
        /// Model-facing notes, in order: a conversion note, then the dimension note.
        hints: Vec<String>,
    },
    /// The image has to be left out, and this is what the model is told instead.
    Err {
        /// One of the two omission messages.
        message: String,
    },
}

/// The bytes to work on and the type they are known to be, `NormalizedImage`.
struct NormalizedImage {
    bytes: Vec<u8>,
    mime_type: String,
    /// The type given up on the way, when the bytes had to be converted.
    converted_from: Option<String>,
}

/// `processImage`: normalize, resize if asked, and report the notes.
#[must_use]
pub fn process_image(
    bytes: &[u8],
    mime_type: &str,
    options: Option<&ProcessImageOptions>,
) -> ProcessImageResult {
    let auto_resize_images = options
        .and_then(|options| options.auto_resize_images)
        .unwrap_or(true);
    let Some(normalized) = normalize_image(bytes, mime_type) else {
        return ProcessImageResult::Err {
            message: CONVERT_FAILED.to_owned(),
        };
    };

    if auto_resize_images {
        let resize_options = options.and_then(|options| options.resize_options.as_ref());
        let Some(resized) = resize_image(&normalized.bytes, &normalized.mime_type, resize_options)
        else {
            return ProcessImageResult::Err {
                message: RESIZE_FAILED.to_owned(),
            };
        };

        let mut hints: Vec<String> = Vec::new();
        if let Some(hint) =
            conversion_hint(normalized.converted_from.as_deref(), &resized.mime_type)
        {
            hints.push(hint);
        }
        if let Some(note) = format_dimension_note(&resized) {
            hints.push(note);
        }

        return ProcessImageResult::Ok {
            data: resized.data,
            mime_type: resized.mime_type,
            hints,
        };
    }

    let mut hints: Vec<String> = Vec::new();
    if let Some(hint) = conversion_hint(normalized.converted_from.as_deref(), &normalized.mime_type)
    {
        hints.push(hint);
    }

    ProcessImageResult::Ok {
        data: dpi_tui::base64::base64_encode(&normalized.bytes),
        mime_type: normalized.mime_type,
        hints,
    }
}

/// `normalizeImage`: the bytes with the MIME type they will be attached as, or `None` when they are
/// neither a supported type nor convertible to PNG.
fn normalize_image(bytes: &[u8], mime_type: &str) -> Option<NormalizedImage> {
    if let Some(normalized_mime_type) = normalize_supported_image_mime_type(mime_type) {
        return Some(NormalizedImage {
            // The original passes the caller's `Uint8Array` through; ownership needs the bytes here,
            // which is one copy per image rather than one per step.
            bytes: bytes.to_vec(),
            mime_type: normalized_mime_type.to_owned(),
            converted_from: None,
        });
    }

    let png_bytes = convert_image_bytes_to_png(bytes)?;
    Some(NormalizedImage {
        bytes: png_bytes,
        mime_type: "image/png".to_owned(),
        converted_from: Some(base_mime_type(mime_type)),
    })
}

/// `baseMimeType`: the type without parameters, trimmed and lowercased.
fn base_mime_type(mime_type: &str) -> String {
    mime_type
        .split(';')
        .next()
        .unwrap_or(mime_type)
        .trim()
        .to_lowercase()
}

/// `normalizeSupportedImageMimeType`: the canonical provider-accepted type, or `None` when this is
/// not one of them.
fn normalize_supported_image_mime_type(mime_type: &str) -> Option<&'static str> {
    match base_mime_type(mime_type).as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

/// `conversionHint`: the note that an image was converted, or `None` when nothing was converted or
/// the conversion landed on the same type.
fn conversion_hint(from: Option<&str>, to: &str) -> Option<String> {
    let from = from.filter(|from| !from.is_empty() && *from != to)?;
    Some(format!("[Image converted from {from} to {to}.]"))
}
