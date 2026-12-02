// Combines stdin content, `@file` text, and the first CLI positional message for non-interactive mode,
// ported from `cli/initial-message.ts`.

use dpi_ai_core::ImageContent;

use crate::cli::args::Args;

/// Combined initial prompt message and image attachments.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InitialMessageResult {
    pub initial_message: Option<String>,
    pub initial_images: Option<Vec<ImageContent>>,
}

/// Combines stdin content, processed `@file` text, and consumes the first message in `parsed.messages`.
#[must_use]
pub fn build_initial_message(
    parsed: &mut Args,
    file_text: Option<&str>,
    file_images: Option<Vec<ImageContent>>,
    stdin_content: Option<&str>,
) -> InitialMessageResult {
    let mut parts: Vec<String> = Vec::new();
    if let Some(stdin) = stdin_content {
        parts.push(stdin.to_owned());
    }
    if let Some(text) = file_text
        && !text.is_empty()
    {
        parts.push(text.to_owned());
    }
    if !parsed.messages.is_empty() {
        parts.push(parsed.messages.remove(0));
    }

    let initial_message = if parts.is_empty() {
        None
    } else {
        Some(parts.concat())
    };
    let initial_images = file_images.filter(|images| !images.is_empty());

    InitialMessageResult {
        initial_message,
        initial_images,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combines_stdin_files_and_consumes_first_message() {
        let mut args = Args {
            messages: vec!["first prompt".into(), "second".into()],
            ..Args::default()
        };
        let result = build_initial_message(&mut args, Some("<file />\n"), None, Some("stdin:\n"));
        assert_eq!(
            result.initial_message.as_deref(),
            Some("stdin:\n<file />\nfirst prompt")
        );
        assert_eq!(args.messages, vec!["second"]);
    }
}
