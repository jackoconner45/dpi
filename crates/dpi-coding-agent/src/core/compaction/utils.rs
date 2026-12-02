// What compaction and branch summarization share: which files a conversation touched, and how a
// conversation is turned into text a summarizer reads.
//
// `core/compaction/utils.ts` has two halves, and both exist for the same reason: a summary is a
// request of its own, and it must not look like a conversation to continue, nor be larger than the
// history it summarizes.
//
//   * **File operations.** A summary names the files the conversation read and the ones it
//     modified, so a reader of the summary knows what state the tree is in. The sets are collected
//     from the tool calls in assistant messages and from the nested calls a codemode script recorded
//     on its result.
//   * **Serialization.** [`serialize_conversation`] renders a transcript as labelled text blocks
//     (`[User]: ...`, `[Assistant tool calls]: ...`), truncates tool results to
//     [`TOOL_RESULT_MAX_CHARS`], and omits thinking. The last is not tidiness: a provider drops a
//     reasoning block that does not match its request, so including reasoning can make the
//     summarization request larger than the context it is summarizing.
//
// ## One deviation
//
// `truncateForSummary` measures `text.length` and slices with `sliceHead`, both of which count
// **UTF-16 code units**. That is what `String.prototype.length` is, so the port does the same rather
// than counting bytes or `char`s: a truncation marker that reports a different count, or a cut that
// splits a character, is a diff a summarizer would read.

use std::collections::HashSet;

use dpi_ai_core::content::{AssistantContent, UserContentBlock};
use dpi_ai_core::json::JsonObject;
use dpi_ai_core::message::{Message, UserContent};

use crate::truncate::slice_head;

/// The files a conversation read, wrote and edited.
///
/// Three sets rather than one list with a verb, because the summary groups them: a file that was
/// read and then edited is reported as modified, not as both.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileOperations {
    /// Files read.
    pub read: HashSet<String>,
    /// Files written, which creates or replaces a file.
    pub written: HashSet<String>,
    /// Files edited in place.
    pub edited: HashSet<String>,
}

/// `createFileOps`: an empty record.
#[must_use]
pub fn create_file_ops() -> FileOperations {
    FileOperations::default()
}

/// `extractFileOpsFromMessage`: collect the file operations one transcript entry records.
///
/// A tool result is the only entry that can record calls a tool made through a codemode script, so
/// it is read first and then returns; an assistant message is read for its own tool calls; every
/// other role contributes nothing.
pub fn extract_file_ops_from_message(message: &Message, file_ops: &mut FileOperations) {
    match message {
        Message::ToolResult(result) => {
            // Calls made from codemode scripts are recorded on the script's result, not on an
            // assistant message, and each carries the arguments it was called with.
            if let Some(nested) = &result.nested_calls {
                for call in &nested.calls {
                    add_file_op(&call.name, call.arguments.as_ref(), file_ops);
                }
            }
        }
        Message::Assistant(assistant) => {
            for block in &assistant.content {
                if let AssistantContent::ToolCall(call) = block {
                    add_file_op(&call.name, Some(&call.arguments), file_ops);
                }
            }
        }
        Message::System(_) | Message::User(_) => {}
    }
}

/// `addFileOp`: record one call's `path`, which only the three file tools have.
///
/// A call with no string `path` is not a file operation, and neither is a call to any other tool: the
/// switch is over the tool's name, so a `bash` call with a `path` argument is ignored, exactly as the
/// original's `switch` ignores it.
fn add_file_op(tool_name: &str, arguments: Option<&JsonObject>, file_ops: &mut FileOperations) {
    // `typeof args?.path === "string" ? args.path : undefined`, then `if (!path) return`: an empty
    // path is skipped too.
    let Some(path) = arguments
        .and_then(|arguments| arguments.get("path"))
        .and_then(|path| path.as_str())
        .filter(|path| !path.is_empty())
    else {
        return;
    };
    match tool_name {
        "read" => {
            file_ops.read.insert(path.to_owned());
        }
        "write" => {
            file_ops.written.insert(path.to_owned());
        }
        "edit" => {
            file_ops.edited.insert(path.to_owned());
        }
        _ => {}
    }
}

/// `computeFileLists`: the files only read, and the files modified one way or another.
///
/// A file that was both read and modified is modified. Both lists are sorted as JavaScript's
/// `Array.prototype.sort()` sorts: by UTF-16 code unit, not by byte or `char`.
#[must_use]
pub fn compute_file_lists(file_ops: &FileOperations) -> FileLists {
    let modified: HashSet<&str> = file_ops
        .edited
        .iter()
        .chain(file_ops.written.iter())
        .map(String::as_str)
        .collect();
    let read_files = sorted(
        file_ops
            .read
            .iter()
            .filter(|file| !modified.contains(file.as_str()))
            .map(String::as_str),
    );
    let modified_files = sorted(modified.iter().copied());
    FileLists {
        read_files,
        modified_files,
    }
}

/// `{ readFiles, modifiedFiles }`: what [`compute_file_lists`] returns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileLists {
    /// Files read and never modified.
    pub read_files: Vec<String>,
    /// Files written or edited, whichever came first.
    pub modified_files: Vec<String>,
}

/// `formatFileOperations`: the two lists as XML tags a summarizer can quote.
///
/// No lists, no text: a summary of a conversation that touched no files says nothing about files
/// rather than stating two empty tags. The leading blank line separates the tags from the summary
/// prompt's own text.
#[must_use]
pub fn format_file_operations(read_files: &[String], modified_files: &[String]) -> String {
    let mut sections: Vec<String> = Vec::new();
    if !read_files.is_empty() {
        sections.push(format!(
            "<read-files>\n{}\n</read-files>",
            read_files.join("\n")
        ));
    }
    if !modified_files.is_empty() {
        sections.push(format!(
            "<modified-files>\n{}\n</modified-files>",
            modified_files.join("\n")
        ));
    }
    if sections.is_empty() {
        return String::new();
    }
    format!("\n\n{}", sections.join("\n\n"))
}

/// Maximum characters for a tool result in serialized summaries.
const TOOL_RESULT_MAX_CHARS: usize = 2000;

/// `truncateForSummary`: cut text to `max_chars` UTF-16 code units and say how much was dropped.
///
/// Text that fits is returned unchanged, so a caller never sees a marker with a count of zero.
fn truncate_for_summary(text: &str, max_chars: usize) -> String {
    let length = text.encode_utf16().count();
    if length <= max_chars {
        return text.to_owned();
    }
    let truncated_chars = length - max_chars;
    format!(
        "{}\n\n[... {truncated_chars} more characters truncated]",
        slice_head(text, max_chars)
    )
}

/// `serializeConversation`: the transcript as text a summarizer reads as history, not as dialogue.
///
/// Each entry contributes at most what it recorded: a user message its text, an assistant message
/// its text and its tool calls (the call name and the arguments as JSON), a tool result its text cut
/// to [`TOOL_RESULT_MAX_CHARS`]. An empty part is dropped, so a message that carried only thinking
/// contributes nothing, and the parts are joined with a blank line.
#[must_use]
pub fn serialize_conversation(messages: &[Message]) -> String {
    let mut parts: Vec<String> = Vec::new();

    for message in messages {
        match message {
            Message::User(user) => {
                // `contentText(content, "")`: a user message's text blocks are joined with no
                // separator, because a user turn is one run of text.
                let content = user_content_text(&user.content, "");
                if !content.is_empty() {
                    parts.push(format!("[User]: {content}"));
                }
            }
            Message::Assistant(assistant) => {
                let mut tool_calls: Vec<String> = Vec::new();
                for block in &assistant.content {
                    if let AssistantContent::ToolCall(call) = block {
                        // `Object.entries(args).map(([k, v]) => `${k}=${JSON.stringify(v)}`)`:
                        // JavaScript property order, so integer-like keys come first.
                        let arguments = call
                            .arguments
                            .iter_in_property_order()
                            .map(|(key, value)| format!("{key}={}", value.to_json_text()))
                            .collect::<Vec<_>>()
                            .join(", ");
                        tool_calls.push(format!("{}({arguments})", call.name));
                    }
                }

                if assistant
                    .content
                    .iter()
                    .any(|block| matches!(block, AssistantContent::Text(_)))
                {
                    // `contentText(msg.content)` with its default separator, `"\n"`: an assistant
                    // turn's blocks are separate paragraphs.
                    parts.push(format!(
                        "[Assistant]: {}",
                        block_text(&assistant.content, "\n")
                    ));
                }
                if !tool_calls.is_empty() {
                    parts.push(format!("[Assistant tool calls]: {}", tool_calls.join("; ")));
                }
            }
            Message::ToolResult(result) => {
                let content = blocks_text(&result.content, "");
                if !content.is_empty() {
                    parts.push(format!(
                        "[Tool result]: {}",
                        truncate_for_summary(&content, TOOL_RESULT_MAX_CHARS)
                    ));
                }
            }
            // The original's loop has no branch for a system message, so one contributes nothing.
            Message::System(_) => {}
        }
    }

    parts.join("\n\n")
}

/// The system prompt the summarization request is made with.
///
/// It states the task and forbids the two things a summarizer tends to do: continue the
/// conversation, and answer its questions.
pub const SUMMARIZATION_SYSTEM_PROMPT: &str = "You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.\n\nDo NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary.";

/// A user message's content as text: a plain string as it stands, blocks joined by `separator`.
fn user_content_text(content: &UserContent, separator: &str) -> String {
    match content {
        UserContent::Text(text) => text.clone(),
        UserContent::Blocks(blocks) => blocks_text(blocks, separator),
    }
}

/// The text blocks of a user or tool-result content list, joined by `separator`.
fn blocks_text(blocks: &[UserContentBlock], separator: &str) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            UserContentBlock::Text(text) => Some(text.text.as_str()),
            UserContentBlock::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join(separator)
}

/// The text blocks of an assistant content list, joined by `separator`.
fn block_text(blocks: &[AssistantContent], separator: &str) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            AssistantContent::Thinking(_) | AssistantContent::ToolCall(_) => None,
        })
        .collect::<Vec<_>>()
        .join(separator)
}

/// Sorts strings as `Array.prototype.sort()` does: by UTF-16 code unit.
fn sorted<'a>(values: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<&str> = values.collect();
    out.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    out.into_iter().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops(read: &[&str], written: &[&str], edited: &[&str]) -> FileOperations {
        FileOperations {
            read: read.iter().map(|value| (*value).to_owned()).collect(),
            written: written.iter().map(|value| (*value).to_owned()).collect(),
            edited: edited.iter().map(|value| (*value).to_owned()).collect(),
        }
    }

    #[test]
    fn a_file_that_was_read_and_modified_is_modified() {
        let lists = compute_file_lists(&ops(&["b", "a", "c"], &["b"], &["d"]));
        assert_eq!(lists.read_files, vec!["a".to_owned(), "c".to_owned()]);
        assert_eq!(lists.modified_files, vec!["b".to_owned(), "d".to_owned()]);
    }

    #[test]
    fn the_tags_appear_only_for_a_list_that_is_not_empty() {
        assert_eq!(format_file_operations(&[], &[]), "");
        assert_eq!(
            format_file_operations(&["a".to_owned()], &[]),
            "\n\n<read-files>\na\n</read-files>"
        );
        assert_eq!(
            format_file_operations(&["a".to_owned()], &["b".to_owned()]),
            "\n\n<read-files>\na\n</read-files>\n\n<modified-files>\nb\n</modified-files>"
        );
    }

    #[test]
    fn a_short_tool_result_is_not_marked_as_truncated() {
        assert_eq!(truncate_for_summary("short", 2000), "short");
        assert_eq!(truncate_for_summary("short", 5), "short");
    }

    #[test]
    fn a_long_tool_result_reports_how_much_it_dropped() {
        let text = "x".repeat(2010);
        let truncated = truncate_for_summary(&text, TOOL_RESULT_MAX_CHARS);
        assert_eq!(
            truncated,
            format!(
                "{}\n\n[... 10 more characters truncated]",
                "x".repeat(TOOL_RESULT_MAX_CHARS)
            )
        );
    }

    #[test]
    fn truncation_counts_utf16_units_and_cuts_between_characters() {
        // An astral character is two UTF-16 units, so a cut at one unit cannot keep half of it.
        let truncated = truncate_for_summary("😀😀😀", 5);
        assert_eq!(truncated, "😀😀\n\n[... 1 more characters truncated]");
    }

    #[test]
    fn a_conversation_serialises_with_one_label_per_part() {
        let messages = vec![
            Message::User(dpi_ai_core::UserMessage {
                role: dpi_ai_core::message::UserRole::User,
                content: UserContent::Text("hi".to_owned()),
                timestamp: dpi_ai_core::JsNumber::new(0.0),
                extra: dpi_ai_core::Extra::new(),
            }),
            Message::Assistant(dpi_ai_core::AssistantMessage::pending(
                dpi_ai_core::Api::from("anthropic-messages"),
                dpi_ai_core::ProviderId::from("anthropic"),
                "m",
                dpi_ai_core::JsNumber::new(0.0),
            )),
        ];
        assert_eq!(serialize_conversation(&messages), "[User]: hi");
    }

    #[test]
    fn a_tool_result_keeps_its_text_but_a_thinking_block_contributes_nothing() {
        let assistant = dpi_ai_core::AssistantMessage {
            content: vec![
                AssistantContent::Thinking(dpi_ai_core::ThinkingContent::new("reasoning")),
                AssistantContent::Text(dpi_ai_core::TextContent::new("answer")),
            ],
            ..dpi_ai_core::AssistantMessage::pending(
                dpi_ai_core::Api::from("anthropic-messages"),
                dpi_ai_core::ProviderId::from("anthropic"),
                "m",
                dpi_ai_core::JsNumber::new(0.0),
            )
        };
        assert_eq!(
            serialize_conversation(&[Message::Assistant(assistant)]),
            "[Assistant]: answer"
        );
    }

    #[test]
    fn tool_call_arguments_are_rendered_as_javascript_writes_them() {
        let mut arguments = JsonObject::new();
        arguments.insert("path", "a.txt");
        arguments.insert("limit", 5_i64);
        let assistant = dpi_ai_core::AssistantMessage {
            content: vec![AssistantContent::ToolCall(dpi_ai_core::ToolCall::new(
                "call_1", "read", arguments,
            ))],
            ..dpi_ai_core::AssistantMessage::pending(
                dpi_ai_core::Api::from("anthropic-messages"),
                dpi_ai_core::ProviderId::from("anthropic"),
                "m",
                dpi_ai_core::JsNumber::new(0.0),
            )
        };
        assert_eq!(
            serialize_conversation(&[Message::Assistant(assistant)]),
            r#"[Assistant tool calls]: read(path="a.txt", limit=5)"#
        );
    }

    #[test]
    fn only_the_three_file_tools_and_a_string_path_record_an_operation() {
        let mut file_ops = create_file_ops();
        let mut arguments = JsonObject::new();
        arguments.insert("path", "a.txt");
        let mut other = JsonObject::new();
        other.insert("path", 5_i64);
        extract_file_ops_from_message(
            &Message::Assistant(dpi_ai_core::AssistantMessage {
                content: vec![
                    AssistantContent::ToolCall(dpi_ai_core::ToolCall::new(
                        "call_1", "read", arguments,
                    )),
                    AssistantContent::ToolCall(dpi_ai_core::ToolCall::new(
                        "call_2",
                        "bash",
                        JsonObject::from_iter([("path", "ignored")]),
                    )),
                    AssistantContent::ToolCall(dpi_ai_core::ToolCall::new(
                        "call_3", "write", other,
                    )),
                ],
                ..dpi_ai_core::AssistantMessage::pending(
                    dpi_ai_core::Api::from("anthropic-messages"),
                    dpi_ai_core::ProviderId::from("anthropic"),
                    "m",
                    dpi_ai_core::JsNumber::new(0.0),
                )
            }),
            &mut file_ops,
        );
        assert_eq!(file_ops, ops(&["a.txt"], &[], &[]));
    }
}
