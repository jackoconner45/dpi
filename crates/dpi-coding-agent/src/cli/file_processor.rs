// Processes `@file` CLI arguments into XML `<file>` blocks and image attachments,
// ported from `cli/file-processor.ts`.

use std::path::Path;

use base64::Engine as _;
use dpi_ai_core::ImageContent;

use crate::mime::detect_supported_image_mime_type_from_file;
use crate::path_utils::resolve_read_path;
use crate::text::strip_bom;

/// Aggregated `@file` CLI attachment output.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProcessedFiles {
    pub text: String,
    pub images: Vec<ImageContent>,
}

/// Outcome returned by an image preprocessor hook passed into [`process_file_arguments`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessedImageOutcome {
    /// Image accepted with final base64 payload, MIME type, and any size/conversion hints.
    Ok {
        data: String,
        mime_type: String,
        hints: Vec<String>,
    },
    /// Image omitted with explanation text inserted into `<file name="...">...</file>`.
    Omitted { message: String },
}

/// Optional callback resizing or normalizing raw image bytes for inline model limits.
pub type ProcessImageBytesFn<'a> = &'a mut dyn FnMut(&[u8], &str, bool) -> ProcessedImageOutcome;

/// Options configuring [`process_file_arguments`].
pub struct ProcessFileOptions<'a> {
    /// Whether oversized images should be resized when `process_image` is supplied. Default: `true`.
    pub auto_resize_images: bool,
    /// Optional image resizer/normalizer (defaults to base64 pass-through when omitted).
    pub process_image: Option<ProcessImageBytesFn<'a>>,
}

impl Default for ProcessFileOptions<'_> {
    fn default() -> Self {
        Self {
            auto_resize_images: true,
            process_image: None,
        }
    }
}

/// Converts `@file` paths relative to `cwd` into XML `<file>` blocks and image attachments.
///
/// # Errors
/// Returns an error message when any specified file does not exist or cannot be read.
pub fn process_file_arguments(
    file_args: &[String],
    cwd: &str,
    mut options: ProcessFileOptions<'_>,
) -> Result<ProcessedFiles, String> {
    let mut text = String::new();
    let mut images = Vec::new();

    for file_arg in file_args {
        let resolved = resolve_read_path(file_arg, cwd);
        let path = Path::new(&resolved);
        let absolute_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let display_path = absolute_path.to_string_lossy().into_owned();

        let metadata = std::fs::metadata(path)
            .map_err(|_| format!("Error: File not found: {display_path}"))?;
        if metadata.len() == 0 {
            continue;
        }

        if let Ok(Some(mime_type)) = detect_supported_image_mime_type_from_file(path) {
            let bytes = std::fs::read(path)
                .map_err(|err| format!("Error: Could not read file {display_path}: {err}"))?;
            let processed = match options.process_image.as_deref_mut() {
                Some(processor) => processor(&bytes, mime_type, options.auto_resize_images),
                None => ProcessedImageOutcome::Ok {
                    data: base64::engine::general_purpose::STANDARD.encode(&bytes),
                    mime_type: mime_type.to_owned(),
                    hints: Vec::new(),
                },
            };

            match processed {
                ProcessedImageOutcome::Omitted { message } => {
                    text.push_str(&format!("<file name=\"{display_path}\">{message}</file>\n"));
                }
                ProcessedImageOutcome::Ok {
                    data,
                    mime_type,
                    hints,
                } => {
                    images.push(ImageContent::new(data, mime_type));
                    if hints.is_empty() {
                        text.push_str(&format!("<file name=\"{display_path}\"></file>\n"));
                    } else {
                        text.push_str(&format!(
                            "<file name=\"{display_path}\">{}</file>\n",
                            hints.join("\n")
                        ));
                    }
                }
            }
        } else {
            let content = std::fs::read_to_string(path)
                .map_err(|err| format!("Error: Could not read file {display_path}: {err}"))?;
            let clean = strip_bom(&content);
            text.push_str(&format!(
                "<file name=\"{display_path}\">\n{clean}\n</file>\n"
            ));
        }
    }

    Ok(ProcessedFiles { text, images })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_text_files_and_skips_empty_files() {
        let dir = std::env::temp_dir().join(format!("dpi-file-proc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let note = dir.join("note.txt");
        let empty = dir.join("empty.txt");
        std::fs::write(&note, "\u{feff}hello\n").expect("write note");
        std::fs::write(&empty, "").expect("write empty");

        let out = process_file_arguments(
            &[
                note.to_string_lossy().into_owned(),
                empty.to_string_lossy().into_owned(),
            ],
            &dir.to_string_lossy(),
            ProcessFileOptions::default(),
        )
        .expect("process");

        assert!(out.images.is_empty());
        assert!(out.text.contains("note.txt\">\nhello\n\n</file>"));
        assert!(!out.text.contains("empty.txt"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
