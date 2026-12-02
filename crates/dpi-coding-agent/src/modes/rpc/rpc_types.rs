// The wire shapes of the headless protocol: commands in, responses and UI requests out.
//
// `modes/rpc/rpc-types.ts` is a set of TypeScript interfaces, so it has no runtime behaviour. What
// it does fix is the *shape* of every line: which members are present and in what order. This module
// keeps that shape in one place by building `JsonValue`s with `JsonObject` (insertion ordered), and
// by omitting an optional member instead of writing `null` - `JSON.stringify` drops an `undefined`
// member, and a client that parses the line can tell the two apart.

use dpi_ai_core::{JsNumber, JsonObject, JsonValue};

/// The command tags, in the order the original's union declares them.
pub const COMMAND_TYPES: &[&str] = &[
    "prompt",
    "steer",
    "follow_up",
    "abort",
    "clear_queue",
    "new_session",
    "get_state",
    "set_model",
    "cycle_model",
    "get_available_models",
    "set_thinking_level",
    "cycle_thinking_level",
    "get_available_thinking_levels",
    "set_steering_mode",
    "set_follow_up_mode",
    "compact",
    "set_auto_compaction",
    "set_auto_retry",
    "abort_retry",
    "bash",
    "abort_bash",
    "get_session_stats",
    "export_html",
    "switch_session",
    "fork",
    "clone",
    "get_fork_messages",
    "get_entries",
    "get_tree",
    "get_last_assistant_text",
    "set_session_name",
    "get_messages",
    "get_commands",
];

/// `success(id, command, data)`: the response envelope for an answered command.
///
/// An absent id is absent, not `null`, which is what `JSON.stringify` does with the original's
/// optional member. `data` is likewise omitted when there is nothing to return.
#[must_use]
pub fn success(id: Option<&str>, command: &str, data: Option<JsonValue>) -> JsonValue {
    let mut object = JsonObject::new();
    if let Some(id) = id {
        object.insert("id", id);
    }
    object.insert("type", "response");
    object.insert("command", command);
    object.insert("success", true);
    if let Some(data) = data {
        object.insert("data", data);
    }
    JsonValue::Object(object)
}

/// `error(id, command, message)`: the envelope a failed command answers with.
#[must_use]
pub fn failure(id: Option<&str>, command: &str, message: &str) -> JsonValue {
    let mut object = JsonObject::new();
    if let Some(id) = id {
        object.insert("id", id);
    }
    object.insert("type", "response");
    object.insert("command", command);
    object.insert("success", false);
    object.insert("error", message);
    JsonValue::Object(object)
}

/// A command a client can invoke, in the shape `get_commands` reports it.
#[derive(Clone, Debug)]
pub struct RpcCommandSource {
    /// The name, without a leading slash (and with `skill:` for skills).
    pub name: String,
    /// The human-readable description, when the source has one.
    pub description: Option<String>,
    /// The owning resource's source metadata.
    pub source_info: JsonValue,
}

impl RpcCommandSource {
    /// The wire object, with `description` omitted when the source has none.
    #[must_use]
    pub fn to_json(&self, source: &str) -> JsonValue {
        let mut object = JsonObject::new();
        object.insert("name", self.name.clone());
        if let Some(description) = &self.description {
            object.insert("description", description.clone());
        }
        object.insert("source", source);
        object.insert("sourceInfo", self.source_info.clone());
        JsonValue::Object(object)
    }
}

/// `RpcSessionState`, the payload of `get_state`.
#[derive(Clone, Debug)]
pub struct RpcSessionState {
    /// The selected model, or `null` when the session has none.
    pub model: JsonValue,
    /// The current thinking level.
    pub thinking_level: String,
    /// Whether a response is streaming.
    pub is_streaming: bool,
    /// Whether a compaction is running.
    pub is_compacting: bool,
    /// Queue mode for steering messages.
    pub steering_mode: String,
    /// Queue mode for follow-up messages.
    pub follow_up_mode: String,
    /// The session file, when persisted.
    pub session_file: Option<String>,
    /// The session id.
    pub session_id: String,
    /// The session's display name, when set.
    pub session_name: Option<String>,
    /// Whether automatic compaction is on.
    pub auto_compaction_enabled: bool,
    /// Transcript message count.
    pub message_count: usize,
    /// Queued message count.
    pub pending_message_count: usize,
}

impl RpcSessionState {
    /// The wire object, in declaration order.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::new();
        object.insert("model", self.model.clone());
        object.insert("thinkingLevel", self.thinking_level.clone());
        object.insert("isStreaming", self.is_streaming);
        object.insert("isCompacting", self.is_compacting);
        object.insert("steeringMode", self.steering_mode.clone());
        object.insert("followUpMode", self.follow_up_mode.clone());
        if let Some(file) = &self.session_file {
            object.insert("sessionFile", file.clone());
        }
        object.insert("sessionId", self.session_id.clone());
        if let Some(name) = &self.session_name {
            object.insert("sessionName", name.clone());
        }
        object.insert("autoCompactionEnabled", self.auto_compaction_enabled);
        object.insert("messageCount", JsNumber::new(self.message_count as f64));
        object.insert(
            "pendingMessageCount",
            JsNumber::new(self.pending_message_count as f64),
        );
        JsonValue::Object(object)
    }
}

/// One `extension_ui_request` line the RPC host must answer.
#[derive(Clone, Debug)]
pub enum RpcExtensionUiRequest {
    /// A single-choice dialog.
    Select {
        /// Correlation id.
        id: String,
        /// Dialog title.
        title: String,
        /// The choices.
        options: Vec<String>,
        /// Milliseconds before the default answer is used.
        timeout: Option<u64>,
    },
    /// A yes/no dialog.
    Confirm {
        /// Correlation id.
        id: String,
        /// Dialog title.
        title: String,
        /// Question text.
        message: String,
        /// Milliseconds before the default answer is used.
        timeout: Option<u64>,
    },
    /// A free-text dialog.
    Input {
        /// Correlation id.
        id: String,
        /// Dialog title.
        title: String,
        /// Placeholder text.
        placeholder: Option<String>,
        /// Milliseconds before the default answer is used.
        timeout: Option<u64>,
    },
    /// An editor dialog.
    Editor {
        /// Correlation id.
        id: String,
        /// Dialog title.
        title: String,
        /// Initial text.
        prefill: Option<String>,
    },
    /// A notification; no answer is expected.
    Notify {
        /// Correlation id.
        id: String,
        /// Message text.
        message: String,
        /// Severity.
        notify_type: Option<String>,
    },
    /// A status line; no answer is expected.
    SetStatus {
        /// Correlation id.
        id: String,
        /// Status key.
        status_key: String,
        /// Status text, or `None` to clear it.
        status_text: Option<String>,
    },
    /// A widget; no answer is expected.
    SetWidget {
        /// Correlation id.
        id: String,
        /// Widget key.
        widget_key: String,
        /// Lines to show, or `None` to clear it.
        widget_lines: Option<Vec<String>>,
        /// Where the widget sits relative to the editor.
        widget_placement: Option<String>,
    },
    /// A terminal title change; no answer is expected.
    SetTitle {
        /// Correlation id.
        id: String,
        /// The new title.
        title: String,
    },
    /// An editor-text change; no answer is expected.
    SetEditorText {
        /// Correlation id.
        id: String,
        /// The new text.
        text: String,
    },
}

impl RpcExtensionUiRequest {
    /// The wire object, with the request's members in declaration order.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::new();
        object.insert("type", "extension_ui_request");
        let request_id = match self {
            Self::Select { id, .. }
            | Self::Confirm { id, .. }
            | Self::Input { id, .. }
            | Self::Editor { id, .. }
            | Self::Notify { id, .. }
            | Self::SetStatus { id, .. }
            | Self::SetWidget { id, .. }
            | Self::SetTitle { id, .. }
            | Self::SetEditorText { id, .. } => id,
        };
        object.insert("id", request_id.clone());
        match self {
            Self::Select {
                title,
                options,
                timeout,
                ..
            } => {
                object.insert("method", "select");
                object.insert("title", title.clone());
                object.insert("options", json_strings(options));
                if let Some(timeout) = timeout {
                    object.insert("timeout", JsNumber::new(*timeout as f64));
                }
            }
            Self::Confirm {
                title,
                message,
                timeout,
                ..
            } => {
                object.insert("method", "confirm");
                object.insert("title", title.clone());
                object.insert("message", message.clone());
                if let Some(timeout) = timeout {
                    object.insert("timeout", JsNumber::new(*timeout as f64));
                }
            }
            Self::Input {
                title,
                placeholder,
                timeout,
                ..
            } => {
                object.insert("method", "input");
                object.insert("title", title.clone());
                if let Some(placeholder) = placeholder {
                    object.insert("placeholder", placeholder.clone());
                }
                if let Some(timeout) = timeout {
                    object.insert("timeout", JsNumber::new(*timeout as f64));
                }
            }
            Self::Editor { title, prefill, .. } => {
                object.insert("method", "editor");
                object.insert("title", title.clone());
                if let Some(prefill) = prefill {
                    object.insert("prefill", prefill.clone());
                }
            }
            Self::Notify {
                message,
                notify_type,
                ..
            } => {
                object.insert("method", "notify");
                object.insert("message", message.clone());
                if let Some(notify_type) = notify_type {
                    object.insert("notifyType", notify_type.clone());
                }
            }
            Self::SetStatus {
                status_key,
                status_text,
                ..
            } => {
                object.insert("method", "setStatus");
                object.insert("statusKey", status_key.clone());
                if let Some(text) = status_text {
                    object.insert("statusText", text.clone());
                }
            }
            Self::SetWidget {
                widget_key,
                widget_lines,
                widget_placement,
                ..
            } => {
                object.insert("method", "setWidget");
                object.insert("widgetKey", widget_key.clone());
                if let Some(lines) = widget_lines {
                    object.insert("widgetLines", json_strings(lines));
                }
                if let Some(placement) = widget_placement {
                    object.insert("widgetPlacement", placement.clone());
                }
            }
            Self::SetTitle { title, .. } => {
                object.insert("method", "setTitle");
                object.insert("title", title.clone());
            }
            Self::SetEditorText { text, .. } => {
                object.insert("method", "set_editor_text");
                object.insert("text", text.clone());
            }
        }
        JsonValue::Object(object)
    }
}

/// One `extension_ui_response` line from the host.
#[derive(Clone, Debug, PartialEq)]
pub enum RpcExtensionUiResponse {
    /// A string answer to a dialog.
    Value {
        /// The request id.
        id: String,
        /// The answer.
        value: String,
    },
    /// A confirmation answer.
    Confirmed {
        /// The request id.
        id: String,
        /// Whether the host confirmed.
        confirmed: bool,
    },
    /// A cancelled dialog.
    Cancelled {
        /// The request id.
        id: String,
    },
}

impl RpcExtensionUiResponse {
    /// Parses one stdin line, answering `None` when it is not a UI response.
    #[must_use]
    pub fn parse(value: &JsonValue) -> Option<Self> {
        if value.get("type")?.as_str()? != "extension_ui_response" {
            return None;
        }
        let id = value.get("id")?.as_str()?.to_owned();
        if value.get("cancelled").and_then(JsonValue::as_bool) == Some(true) {
            return Some(Self::Cancelled { id });
        }
        if let Some(confirmed) = value.get("confirmed").and_then(JsonValue::as_bool) {
            return Some(Self::Confirmed { id, confirmed });
        }
        let value_text = value.get("value")?.as_str()?.to_owned();
        Some(Self::Value {
            id,
            value: value_text,
        })
    }

    /// The wire object, in declaration order.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::new();
        object.insert("type", "extension_ui_response");
        match self {
            Self::Value { id, value } => {
                object.insert("id", id.clone());
                object.insert("value", value.clone());
            }
            Self::Confirmed { id, confirmed } => {
                object.insert("id", id.clone());
                object.insert("confirmed", *confirmed);
            }
            Self::Cancelled { id } => {
                object.insert("id", id.clone());
                object.insert("cancelled", true);
            }
        }
        JsonValue::Object(object)
    }
}

/// A JSON array of strings, which is how every string-list member is written.
#[must_use]
pub fn json_strings(values: &[String]) -> JsonValue {
    JsonValue::Array(
        values
            .iter()
            .map(|value| JsonValue::String(value.clone()))
            .collect(),
    )
}

/// A JSON array of wire objects.
#[must_use]
pub fn json_objects(values: &[JsonValue]) -> JsonValue {
    JsonValue::Array(values.to_vec())
}
