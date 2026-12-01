// The markdown transform contract: what an extension's transformer receives and returns.
//
// From `core/extensions/types.ts` (`MarkdownMessageType`, `MarkdownTransformContext`,
// `MarkdownTransformer`, `MarkdownTransformerOptions`, `MarkdownTransformerRegistration`).
//
// A transformer is `(markdown, context) -> markdown`: it may rewrite the text before it is parsed, which
// is how an extension adds syntax of its own. The context exists so a transformer can vary by surface
// (a user prompt versus an assistant answer) and by whether the answer is still streaming - a transformer
// that highlights code has to wait for the fence to close.

/// Which surface a piece of markdown is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MarkdownMessageType {
    /// The user's own prompt.
    User,
    /// An assistant answer.
    Assistant,
    /// An assistant's reasoning, rendered separately from its answer.
    AssistantThinking,
    /// An app-defined message.
    Custom,
    /// A summary, such as a compaction or branch summary.
    Summary,
    /// The changelog view.
    Changelog,
}

/// The three surfaces a transformer runs on unless it names others.
///
/// This is the original's default: `["user", "assistant", "assistant-thinking"]`. A summary and the
/// changelog are excluded because they are generated text, not conversation.
pub const DEFAULT_MARKDOWN_TRANSFORMER_SURFACES: &[MarkdownMessageType] = &[
    MarkdownMessageType::User,
    MarkdownMessageType::Assistant,
    MarkdownMessageType::AssistantThinking,
];

/// Every message type, in the original's union order.
pub const MARKDOWN_MESSAGE_TYPES: &[MarkdownMessageType] = &[
    MarkdownMessageType::User,
    MarkdownMessageType::Assistant,
    MarkdownMessageType::AssistantThinking,
    MarkdownMessageType::Custom,
    MarkdownMessageType::Summary,
    MarkdownMessageType::Changelog,
];

impl MarkdownMessageType {
    /// The wire spelling, which is what `messageType` carries on the event.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::AssistantThinking => "assistant-thinking",
            Self::Custom => "custom",
            Self::Summary => "summary",
            Self::Changelog => "changelog",
        }
    }
}

/// What a transformer is told about the text it is given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkdownTransformContext {
    /// Which surface the text is on.
    pub message_type: MarkdownMessageType,
    /// Whether the message is still arriving.
    ///
    /// Read per transform rather than captured at construction: a component reused across a stream must
    /// see the stream end, which is the original's reason for passing a closure.
    pub is_streaming: bool,
    /// The width the text will occupy, for a transformer that wraps or aligns.
    pub available_width: usize,
    /// The persisted session entry's id, when rendering from a stored entry.
    pub message_id: Option<String>,
    /// The persisted session entry's timestamp, when rendering from a stored entry.
    pub timestamp: Option<String>,
}

/// Rewrites markdown before it is parsed.
pub type MarkdownTransformer =
    std::sync::Arc<dyn Fn(&str, &MarkdownTransformContext) -> String + Send + Sync>;

/// A transformer with the surfaces it runs on.
#[derive(Clone)]
pub struct MarkdownTransformerRegistration {
    /// The transformer.
    pub transformer: MarkdownTransformer,
    /// The surfaces it runs on, already resolved to the default when the extension named none.
    pub message_types: Vec<MarkdownMessageType>,
}

impl std::fmt::Debug for MarkdownTransformerRegistration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MarkdownTransformerRegistration")
            .field("message_types", &self.message_types)
            .finish_non_exhaustive()
    }
}
