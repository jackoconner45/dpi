// The coding agent's own transcript entries, and the conversion into what an LLM reads.
//
// `core/messages.ts` grows `AgentMessage` by declaration merging with four custom roles: a bash
// execution, an extension-injected message, a branch summary and a compaction summary. The loop only
// ever reads `role` off a transcript entry, and only `convertToLlm` turns one into a `dpi-ai`
// `Message`, so that is the seam the port uses: [`dpi_agent::CustomAgentMessage`] carries the role and
// a JSON payload, and this module is the explicit conversion.
//
// The four entry types are modelled as Rust structs because their members are what a caller reads
// (`exit_code`, `truncated`), and converting from the payload in one place keeps the JSON shape in a
// single definition.
//
// ## The one deviation
//
// `dpi_agent`'s `default_convert_to_llm` drops a custom entry rather than passing it through as a
// `Message` cast, so a caller must register [`convert_to_llm`] as its transformer. The original keeps
// the entries in the transcript and expects the agent to call its `convertToLlm`, which is the same
// arrangement; the difference is that forgetting it here drops the entry instead of sending it to the
// provider as a raw object.

use dpi_agent::{AgentMessage, CustomAgentMessage};
use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::message::{Message, UserContent, UserMessage, UserRole};
use dpi_ai_core::{Extra, JsNumber, JsonObject, JsonValue, TextContent};

/// The prefix the original wraps a compaction summary in, so the model can tell it from a prompt.
pub const COMPACTION_SUMMARY_PREFIX: &str = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n";

/// The suffix of a compaction summary.
pub const COMPACTION_SUMMARY_SUFFIX: &str = "\n</summary>";

/// The prefix the original wraps a branch summary in.
pub const BRANCH_SUMMARY_PREFIX: &str =
    "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n";

/// The suffix of a branch summary.
pub const BRANCH_SUMMARY_SUFFIX: &str = "</summary>";

/// The transcript roles this package adds, in the order the original's switch tests them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodingAgentRole {
    /// A `!` command the user ran.
    BashExecution,
    /// A message an extension injected with `sendMessage()`.
    Custom,
    /// A summary of the branch this conversation came back from.
    BranchSummary,
    /// The summary that replaced compacted history.
    CompactionSummary,
}

impl CodingAgentRole {
    /// The role's wire spelling, which is also the original's union member.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            CodingAgentRole::BashExecution => "bashExecution",
            CodingAgentRole::Custom => "custom",
            CodingAgentRole::BranchSummary => "branchSummary",
            CodingAgentRole::CompactionSummary => "compactionSummary",
        }
    }
}

/// A `!` command the user ran, with the output it produced.
///
/// `timestamp` is milliseconds since the epoch, as the original's `Date.getTime()` is.
#[derive(Clone, Debug, PartialEq)]
pub struct BashExecutionMessage {
    /// The command line, which the model is shown verbatim.
    pub command: String,
    /// What it wrote, combined from stdout and stderr.
    pub output: String,
    /// The exit code, or `None` when it never exited normally (a signal, or a cancel that raced it).
    pub exit_code: Option<i64>,
    /// Whether it was cancelled.
    pub cancelled: bool,
    /// Whether the output was cut down to fit the transcript.
    pub truncated: bool,
    /// Where the full output was saved, when it was truncated and could be saved.
    pub full_output_path: Option<String>,
    /// Why the full output could not be saved, when it was truncated and could not be.
    pub full_output_error: Option<String>,
    /// When the command ran, in milliseconds since the epoch.
    pub timestamp: JsNumber,
    /// Whether this entry is kept out of the model's context, which the `!!` prefix does.
    pub exclude_from_context: bool,
}

/// A message an extension injected into the conversation.
#[derive(Clone, Debug, PartialEq)]
pub struct CustomMessage {
    /// The extension's own type name, which its renderer keys on.
    pub custom_type: String,
    /// The message body.
    pub content: MessageContent,
    /// Whether the user sees it, independently of whether the model does.
    pub display: bool,
    /// Whatever the extension attached for its own renderer.
    pub details: Option<JsonValue>,
    /// When it was injected, in milliseconds since the epoch.
    pub timestamp: JsNumber,
}

/// A custom message's body: either plain text or content blocks.
///
/// The original allows `string | (TextContent | ImageContent)[]` and turns the string into one text
/// block at conversion time. Keeping the two apart here means the conversion makes that decision in
/// one place rather than each constructor guessing.
#[derive(Clone, Debug, PartialEq)]
pub enum MessageContent {
    /// A plain string, converted to a single text block.
    Text(String),
    /// Content blocks, passed through.
    Blocks(Vec<UserContentBlock>),
}

/// A summary of a branch the conversation came back from.
#[derive(Clone, Debug, PartialEq)]
pub struct BranchSummaryMessage {
    /// The summary text, without the wrapper the conversion adds.
    pub summary: String,
    /// The id of the branch's origin entry, or `None` for the root.
    pub from_id: Option<String>,
    /// When it was written, in milliseconds since the epoch.
    pub timestamp: JsNumber,
}

/// The summary that replaced compacted history.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionSummaryMessage {
    /// The summary text, without the wrapper the conversion adds.
    pub summary: String,
    /// How many tokens the history held before it was compacted.
    pub tokens_before: i64,
    /// When it was written, in milliseconds since the epoch.
    pub timestamp: JsNumber,
}

impl BashExecutionMessage {
    /// A finished command's entry.
    #[must_use]
    pub fn new(command: impl Into<String>, output: impl Into<String>, timestamp: JsNumber) -> Self {
        Self {
            command: command.into(),
            output: output.into(),
            exit_code: None,
            cancelled: false,
            truncated: false,
            full_output_path: None,
            full_output_error: None,
            timestamp,
            exclude_from_context: false,
        }
    }

    /// The entry as a transcript message, with the role the conversion tests for.
    #[must_use]
    pub fn to_agent_message(&self) -> AgentMessage {
        let mut object = JsonObject::new();
        object.insert("role", CodingAgentRole::BashExecution.as_str());
        object.insert("command", self.command.clone());
        object.insert("output", self.output.clone());
        // `undefined` is absent, not `null`: `JSON.stringify` drops an undefined member, and a
        // reader that distinguishes "no exit code" from "exited with no code" reads the difference.
        if let Some(code) = self.exit_code {
            object.insert("exitCode", JsonValue::Number(JsNumber::new(code as f64)));
        }
        object.insert("cancelled", self.cancelled);
        object.insert("truncated", self.truncated);
        if let Some(path) = &self.full_output_path {
            object.insert("fullOutputPath", path.clone());
        }
        if let Some(error) = &self.full_output_error {
            object.insert("fullOutputError", error.clone());
        }
        object.insert("timestamp", JsonValue::Number(self.timestamp));
        // Written only when set, like every other optional member: the `!` command's entry has no
        // `excludeFromContext` at all, and only `!!` adds one.
        if self.exclude_from_context {
            object.insert("excludeFromContext", true);
        }
        to_custom(CodingAgentRole::BashExecution, object)
    }

    /// The entry behind an `AgentMessage`, when it is a bash execution.
    ///
    /// The reverse of [`Self::to_agent_message`], so a reloaded transcript renders the command that
    /// produced it instead of skipping an entry it does not understand.
    #[must_use]
    pub fn from_agent_message(message: &AgentMessage) -> Option<Self> {
        let AgentMessage::Custom(custom) = message else {
            return None;
        };
        if custom.role != CodingAgentRole::BashExecution.as_str() {
            return None;
        }
        let object = custom.data.as_object()?;
        let text = |key: &str| {
            object
                .get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        };
        Some(Self {
            command: text("command")?,
            output: text("output").unwrap_or_default(),
            exit_code: object
                .get("exitCode")
                .and_then(JsonValue::as_number)
                .map(|code| code.get() as i64),
            cancelled: object
                .get("cancelled")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
            truncated: object
                .get("truncated")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
            full_output_path: text("fullOutputPath"),
            full_output_error: text("fullOutputError"),
            timestamp: object
                .get("timestamp")
                .and_then(JsonValue::as_number)
                .unwrap_or_else(|| JsNumber::new(0.0)),
            exclude_from_context: object
                .get("excludeFromContext")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
        })
    }

    /// The text the model is shown for this execution.
    ///
    /// The original builds it as the command in backticks, then the output in a fenced block or
    /// `(no output)`, then a cancel or a non-zero exit, then a truncation note. The order matters
    /// because it is what a model reads.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut text = format!("Ran `{}`\n", self.command);
        if self.output.is_empty() {
            text.push_str("(no output)");
        } else {
            text.push_str(&format!("```\n{}\n```", self.output));
        }
        if self.cancelled {
            text.push_str("\n\n(command cancelled)");
        } else if let Some(code) = self.exit_code {
            if code != 0 {
                text.push_str(&format!("\n\nCommand exited with code {code}"));
            }
        }
        if self.truncated {
            text.push_str(&format!("\n\n[{}]", self.truncation_note()));
        }
        text
    }

    /// What a truncated execution says about its full output: where it is, or why it is not there.
    #[must_use]
    pub fn truncation_note(&self) -> String {
        if let Some(path) = &self.full_output_path {
            return format!("Output truncated. Full output: {path}");
        }
        if let Some(error) = &self.full_output_error {
            return format!("Output truncated. Could not save the full output: {error}");
        }
        "Output truncated".to_owned()
    }
}

impl CustomMessage {
    /// An injected message, visible to the user and to the model.
    #[must_use]
    pub fn new(
        custom_type: impl Into<String>,
        content: MessageContent,
        timestamp: JsNumber,
    ) -> Self {
        Self {
            custom_type: custom_type.into(),
            content,
            display: true,
            details: None,
            timestamp,
        }
    }

    /// The entry as a transcript message.
    #[must_use]
    pub fn to_agent_message(&self) -> AgentMessage {
        // The stored entry keeps the body as the caller wrote it: a string stays a string, and the
        // conversion is what wraps it in a text block. Recorded, so this is not an implementation
        // detail - a reader of the transcript sees `content: "…"` for a string body.
        let content = match &self.content {
            MessageContent::Text(text) => JsonValue::String(text.clone()),
            MessageContent::Blocks(blocks) => JsonValue::Array(
                blocks
                    .iter()
                    .map(|block| match block {
                        UserContentBlock::Text(text) => text_block_json(&text.text),
                        UserContentBlock::Image(image) => image_block_json(image),
                    })
                    .collect(),
            ),
        };
        let mut object = JsonObject::new();
        object.insert("role", CodingAgentRole::Custom.as_str());
        object.insert("customType", self.custom_type.clone());
        object.insert("content", content);
        object.insert("display", self.display);
        if let Some(details) = &self.details {
            object.insert("details", details.clone());
        }
        object.insert("timestamp", JsonValue::Number(self.timestamp));
        to_custom(CodingAgentRole::Custom, object)
    }
}

impl BranchSummaryMessage {
    /// A branch summary entry written at `timestamp`.
    #[must_use]
    pub fn new(summary: impl Into<String>, from_id: Option<String>, timestamp: JsNumber) -> Self {
        Self {
            summary: summary.into(),
            from_id,
            timestamp,
        }
    }

    /// The entry as a transcript message.
    #[must_use]
    pub fn to_agent_message(&self) -> AgentMessage {
        let mut object = JsonObject::new();
        object.insert("role", CodingAgentRole::BranchSummary.as_str());
        object.insert("summary", self.summary.clone());
        // Only a branch summary's `fromId` is optional; an absent one is absent, not `null`.
        if let Some(from_id) = &self.from_id {
            object.insert("fromId", from_id.clone());
        }
        object.insert("timestamp", JsonValue::Number(self.timestamp));
        to_custom(CodingAgentRole::BranchSummary, object)
    }
}

impl CompactionSummaryMessage {
    /// A compaction summary entry written at `timestamp`.
    #[must_use]
    pub fn new(summary: impl Into<String>, tokens_before: i64, timestamp: JsNumber) -> Self {
        Self {
            summary: summary.into(),
            tokens_before,
            timestamp,
        }
    }

    /// The entry as a transcript message.
    #[must_use]
    pub fn to_agent_message(&self) -> AgentMessage {
        let mut object = JsonObject::new();
        object.insert("role", CodingAgentRole::CompactionSummary.as_str());
        object.insert("summary", self.summary.clone());
        object.insert(
            "tokensBefore",
            JsonValue::Number(JsNumber::new(self.tokens_before as f64)),
        );
        object.insert("timestamp", JsonValue::Number(self.timestamp));
        to_custom(CodingAgentRole::CompactionSummary, object)
    }
}

/// Converts transcript entries into the messages an LLM understands.
///
/// This is the transformer the original passes as `transformToLlm`: the four custom roles become user
/// messages, a bash execution excluded with `!!` is dropped, and every `Message` passes through
/// unchanged. Registering it is what makes a custom entry reach the provider at all, since
/// `dpi_agent`'s default conversion drops custom entries rather than casting them.
#[must_use]
pub fn convert_to_llm(messages: &[AgentMessage]) -> Vec<Message> {
    messages.iter().filter_map(convert_one).collect()
}

/// Converts one entry, or `None` when it is excluded from the model's context.
fn convert_one(message: &AgentMessage) -> Option<Message> {
    match message {
        AgentMessage::Llm(inner) => Some(inner.clone()),
        AgentMessage::Custom(custom) => convert_custom(custom),
    }
}

/// Converts one custom entry by its role, ignoring a role this package does not define.
///
/// The original's exhaustive `switch` has no default that can fire: declaration merging means every
/// role in a transcript came from this module. Here a transcript read from disk may carry any role,
/// which is a decided trust boundary, so an unknown one is dropped rather than refused.
fn convert_custom(custom: &CustomAgentMessage) -> Option<Message> {
    let data = &custom.data;
    match custom.role.as_str() {
        "bashExecution" => {
            let entry = bash_execution_from(data)?;
            if entry.exclude_from_context {
                return None;
            }
            Some(user_text(entry.to_text(), entry.timestamp))
        }
        "custom" => {
            let entry = custom_message_from(data)?;
            let blocks = match entry.content {
                MessageContent::Text(text) => vec![UserContentBlock::Text(TextContent::new(text))],
                MessageContent::Blocks(blocks) => blocks,
            };
            Some(Message::User(UserMessage {
                role: UserRole::User,
                content: UserContent::Blocks(blocks),
                timestamp: entry.timestamp,
                extra: Extra::new(),
            }))
        }
        "branchSummary" => {
            let entry = branch_summary_from(data)?;
            Some(user_text(
                format!(
                    "{}{}{}",
                    BRANCH_SUMMARY_PREFIX, entry.summary, BRANCH_SUMMARY_SUFFIX
                ),
                entry.timestamp,
            ))
        }
        "compactionSummary" => {
            let entry = compaction_summary_from(data)?;
            Some(user_text(
                format!(
                    "{}{}{}",
                    COMPACTION_SUMMARY_PREFIX, entry.summary, COMPACTION_SUMMARY_SUFFIX
                ),
                entry.timestamp,
            ))
        }
        _ => None,
    }
}

/// Builds a one-block user message, the shape every converted custom entry has.
fn user_text(text: String, timestamp: JsNumber) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: UserContent::Blocks(vec![UserContentBlock::Text(TextContent::new(text))]),
        timestamp,
        extra: Extra::new(),
    })
}

/// Wraps a payload as a custom transcript entry with its role.
fn to_custom(role: CodingAgentRole, payload: JsonObject) -> AgentMessage {
    AgentMessage::Custom(CustomAgentMessage::with_data(
        role.as_str(),
        JsonValue::Object(payload),
    ))
}

/// A text block's wire shape.
fn text_block_json(text: &str) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("type", "text");
    object.insert("text", text);
    JsonValue::Object(object)
}

/// An image block's wire shape.
fn image_block_json(image: &dpi_ai_core::ImageContent) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("type", "image");
    object.insert("data", image.data.clone());
    object.insert("mimeType", image.mime_type.clone());
    JsonValue::Object(object)
}

/// Reads a number that must be present, as the original's `timestamp: number` is.
fn number_at(data: &JsonValue, key: &str) -> Option<JsNumber> {
    data.get(key)?.as_number()
}

/// Reads a string that must be present.
fn string_at(data: &JsonValue, key: &str) -> Option<String> {
    data.get(key)?.as_str().map(str::to_owned)
}

/// Reads an optional string.
fn opt_string_at(data: &JsonValue, key: &str) -> Option<String> {
    data.get(key)
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

/// Reads an optional boolean, defaulting to `false` as an absent flag does.
fn flag_at(data: &JsonValue, key: &str) -> bool {
    data.get(key)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// Rebuilds a bash execution from its payload.
fn bash_execution_from(data: &JsonValue) -> Option<BashExecutionMessage> {
    Some(BashExecutionMessage {
        command: string_at(data, "command")?,
        output: string_at(data, "output")?,
        exit_code: number_at(data, "exitCode").map(|n| n.get() as i64),
        cancelled: flag_at(data, "cancelled"),
        truncated: flag_at(data, "truncated"),
        full_output_path: opt_string_at(data, "fullOutputPath"),
        full_output_error: opt_string_at(data, "fullOutputError"),
        timestamp: number_at(data, "timestamp")?,
        exclude_from_context: flag_at(data, "excludeFromContext"),
    })
}

/// Rebuilds an injected message from its payload.
fn custom_message_from(data: &JsonValue) -> Option<CustomMessage> {
    let content = match data.get("content")? {
        JsonValue::String(text) => MessageContent::Text(text.clone()),
        other => {
            let list = other.as_array()?;
            let mut out = Vec::with_capacity(list.len());
            for block in list {
                match block.get("type")?.as_str()? {
                    "text" => out.push(UserContentBlock::Text(TextContent::new(string_at(
                        block, "text",
                    )?))),
                    "image" => out.push(UserContentBlock::Image(dpi_ai_core::ImageContent::new(
                        string_at(block, "data")?,
                        string_at(block, "mimeType")?,
                    ))),
                    _ => return None,
                }
            }
            MessageContent::Blocks(out)
        }
    };
    Some(CustomMessage {
        custom_type: string_at(data, "customType")?,
        content,
        display: flag_at(data, "display"),
        details: data
            .get("details")
            .filter(|value| !value.is_null())
            .cloned(),
        timestamp: number_at(data, "timestamp")?,
    })
}

/// Rebuilds a branch summary from its payload.
fn branch_summary_from(data: &JsonValue) -> Option<BranchSummaryMessage> {
    Some(BranchSummaryMessage {
        summary: string_at(data, "summary")?,
        from_id: opt_string_at(data, "fromId"),
        timestamp: number_at(data, "timestamp")?,
    })
}

/// Rebuilds a compaction summary from its payload.
fn compaction_summary_from(data: &JsonValue) -> Option<CompactionSummaryMessage> {
    Some(CompactionSummaryMessage {
        summary: string_at(data, "summary")?,
        tokens_before: number_at(data, "tokensBefore")?.get() as i64,
        timestamp: number_at(data, "timestamp")?,
    })
}
