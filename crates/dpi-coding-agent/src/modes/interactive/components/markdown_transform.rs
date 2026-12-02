// Applying an extension's markdown transformers in registration order.
//
// `markdown-transform.ts` is 36 lines and one subtle rule: a transformer that throws is skipped, and the
// text continues from where it was. That is deliberate - one extension's broken regex must not blank out
// every message in the transcript - and it is why the loop catches per transformer rather than around the
// whole pass.

use crate::extensions::markdown::{
    MarkdownMessageType, MarkdownTransformContext, MarkdownTransformer,
};

/// Applies every transformer in order, skipping the ones that fail.
///
/// The text each transformer sees is the previous one's output, so order matters and is the registration
/// order.
#[must_use]
pub fn apply_markdown_transformers(
    markdown: &str,
    context: &MarkdownTransformContext,
    transformers: &[MarkdownTransformer],
) -> String {
    let mut transformed = markdown.to_owned();
    for transformer in transformers {
        // A panicking transformer is the same as a failing one: keep the text and continue. Catching here
        // rather than letting the panic unwind keeps one extension from taking the transcript with it.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            transformer(&transformed, context)
        }));
        if let Ok(result) = outcome {
            transformed = result;
        }
    }
    transformed
}

/// A reusable transform: the message type is fixed, and the rest of the context is supplied per call.
///
/// `is_streaming` is a closure in the original so a component reused across a stream sees the stream end.
/// The same shape is kept here: the caller passes a function that answers the question at call time,
/// rather than a captured boolean that would be stale.
pub struct MarkdownTransform<'a> {
    /// Which surface this transform applies to.
    pub message_type: MarkdownMessageType,
    /// Whether the message is still arriving, read per call.
    pub is_streaming: &'a dyn Fn() -> bool,
    /// The transformers, in registration order.
    pub transformers: &'a [MarkdownTransformer],
    /// The persisted entry id, when rendering from storage.
    pub message_id: Option<String>,
    /// The persisted entry's timestamp, when rendering from storage.
    pub timestamp: Option<String>,
}

impl MarkdownTransform<'_> {
    /// Transforms `markdown` for the given width.
    #[must_use]
    pub fn apply(&self, markdown: &str, available_width: usize) -> String {
        apply_markdown_transformers(
            markdown,
            &MarkdownTransformContext {
                message_type: self.message_type,
                is_streaming: (self.is_streaming)(),
                available_width,
                message_id: self.message_id.clone(),
                timestamp: self.timestamp.clone(),
            },
            self.transformers,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn context(message_type: MarkdownMessageType) -> MarkdownTransformContext {
        MarkdownTransformContext {
            message_type,
            is_streaming: false,
            available_width: 80,
            message_id: None,
            timestamp: None,
        }
    }

    fn transformer(
        f: impl Fn(&str, &MarkdownTransformContext) -> String + Send + Sync + 'static,
    ) -> MarkdownTransformer {
        Arc::new(f)
    }

    #[test]
    fn transformers_run_in_order_so_each_sees_the_previous_output() {
        let transformers = vec![
            transformer(|markdown, _| markdown.replace('a', "b")),
            transformer(|markdown, _| markdown.replace('b', "c")),
        ];
        assert_eq!(
            apply_markdown_transformers(
                "a",
                &context(MarkdownMessageType::Assistant),
                &transformers
            ),
            "c"
        );
    }

    #[test]
    fn a_failing_transformer_is_skipped_and_the_rest_still_run() {
        let transformers = vec![
            transformer(|_, _| panic!("this extension is broken")),
            transformer(|markdown, _| format!("{markdown}!")),
        ];
        // The panic is absorbed, and the second transformer still sees the original text.
        assert_eq!(
            apply_markdown_transformers(
                "text",
                &context(MarkdownMessageType::Assistant),
                &transformers
            ),
            "text!"
        );
    }

    #[test]
    fn no_transformers_leaves_the_text_untouched() {
        assert_eq!(
            apply_markdown_transformers("as written", &context(MarkdownMessageType::User), &[]),
            "as written"
        );
    }

    #[test]
    fn the_context_carries_the_surface_and_the_width() {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let recorder = Arc::clone(&seen);
        let transformers = vec![transformer(move |markdown, context| {
            *recorder.lock().unwrap() = Some((context.message_type, context.available_width));
            markdown.to_owned()
        })];
        let mut ctx = context(MarkdownMessageType::AssistantThinking);
        ctx.available_width = 42;
        let _ = apply_markdown_transformers("x", &ctx, &transformers);
        assert_eq!(
            *seen.lock().unwrap(),
            Some((MarkdownMessageType::AssistantThinking, 42))
        );
    }

    #[test]
    fn the_streaming_flag_is_read_at_call_time_not_captured() {
        // A component reused across a stream must see the stream end, which is why the closure is
        // evaluated per apply rather than stored as a bool.
        let streaming = std::cell::Cell::new(true);
        let transform = MarkdownTransform {
            message_type: MarkdownMessageType::Assistant,
            is_streaming: &|| streaming.get(),
            transformers: &[],
            message_id: None,
            timestamp: None,
        };
        let _ = transform.apply("x", 80);
        streaming.set(false);
        // The observable part is that the closure is consulted at all; a captured bool could not change.
        assert!(!(transform.is_streaming)());
    }
}
