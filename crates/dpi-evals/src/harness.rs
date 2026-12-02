// The pure parts of `packages/evals/src/harness.ts`, plus the `vitest-evals` normalization types.
//
// `createPiCodingAgentHarness` / `createPiDocumentationEvalHarness` wrap a live `AgentSession` in a
// `vitest-evals` `Harness`; there is no Rust equivalent of `vitest-evals` and dpi-coding-agent's
// session construction pieces are excluded there, so that wiring is NOT ported (see docs/GAPS.md).
// What is ported, faithfully and tested, is everything in `harness.ts` that does not need a running
// session or the `vitest-evals` framework:
//
//   * `resolveModelSelection` -> [`resolve_model_selection`]
//   * `applyIsolatedEnvironment` -> [`isolated_environment`] (a pure change plan; Rust 2024 makes
//     `std::env::set_var` `unsafe`, and this crate denies `unsafe`, so the caller applies it —
//     the same split dpi-coding-agent's `restore_sandbox_env` uses)
//   * `resolveSandboxIdentity` / `parseSandboxId` -> [`resolve_sandbox_identity`], [`SandboxIdentity`]
//   * `toTranscriptEvents` -> [`to_transcript_events`], producing `vitest-evals` `TranscriptEvent`s
//   * `seedWorkspace` -> [`seed_workspace`]
//   * `verifySystemPrompt` -> [`verify_system_prompt`]
//   * `resolveDocumentationVariant` -> [`resolve_documentation_variant`]
//   * `excludePiDocumentation` -> [`exclude_pi_documentation`]
//   * `DOCUMENTATION_EVAL_TOOLS` -> [`DOCUMENTATION_EVAL_TOOLS`]
//   * `DpiCodingAgentInput`, `DpiCodingAgentModelSelection`, `DpiRunDiagnostics`, `SimpleHarnessResult`
//   * `vitest-evals` `JsonValue`, `normalizeRecord`, `toJsonValue`, `normalizeMetadata`,
//     `UsageSummary`, `TimingSummary`, `TranscriptEvent`, `SimpleHarnessResult`, and the
//     `normalizeHarnessRun` core for simple results -> [`normalize_harness_run`]

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use dpi_agent::AgentMessage;
use dpi_ai_core::content::{AssistantContent, UserContentBlock};
use dpi_ai_core::message::{Message, UserContent};
use dpi_ai_core::text::{ContentBlock, content_text};
use dpi_ai_core::{JsonObject, JsonValue};
use serde::{Deserialize, Serialize};

use crate::plan::DocumentationVariant;
use crate::vitest_report::{TimingSummary, UsageSummary};

/// `vitest-evals` `JsonValue`; dpi-ai-core's `JsonValue` is the same JSON shape.
pub type Json = JsonValue;

/// `vitest-evals` `TranscriptEvent`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptEvent {
    /// A message; `role` is `system` / `user` / `assistant`.
    #[serde(rename = "message")]
    Message {
        /// `system`, `user`, or `assistant`.
        role: TranscriptRole,
        /// Message content; `vitest-evals` allows any JSON.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<JsonValue>,
        /// Extra metadata.
        #[serde(skip_serializing_if = "Option::is_none")]
        metadata: Option<JsonObject>,
    },
    /// A tool call. `type: "tool_call"`.
    ToolCall {
        /// Provider call id.
        id: String,
        /// Tool name.
        name: String,
        /// Arguments as a JSON object.
        #[serde(skip_serializing_if = "Option::is_none")]
        arguments: Option<JsonObject>,
        /// Start timestamp.
        #[serde(skip_serializing_if = "Option::is_none", rename = "startedAt")]
        started_at: Option<String>,
        /// Finish timestamp.
        #[serde(skip_serializing_if = "Option::is_none", rename = "finishedAt")]
        finished_at: Option<String>,
        /// Duration in ms.
        #[serde(skip_serializing_if = "Option::is_none", rename = "durationMs")]
        duration_ms: Option<f64>,
        /// Extra metadata.
        #[serde(skip_serializing_if = "Option::is_none")]
        metadata: Option<JsonObject>,
    },
    /// A tool result. `type: "tool_result"`.
    ToolResult {
        /// The `tool_call` id this answers.
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        /// Tool name.
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Content; text or structured JSON.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<JsonValue>,
        /// `{ message }` when the tool failed.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<TranscriptError>,
        /// Start timestamp.
        #[serde(skip_serializing_if = "Option::is_none", rename = "startedAt")]
        started_at: Option<String>,
        /// Finish timestamp.
        #[serde(skip_serializing_if = "Option::is_none", rename = "finishedAt")]
        finished_at: Option<String>,
        /// Duration in ms.
        #[serde(skip_serializing_if = "Option::is_none", rename = "durationMs")]
        duration_ms: Option<f64>,
        /// Extra metadata.
        #[serde(skip_serializing_if = "Option::is_none")]
        metadata: Option<JsonObject>,
    },
}

/// `TranscriptEvent.role`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptRole {
    /// `system`.
    System,
    /// `user`.
    User,
    /// `assistant`.
    Assistant,
}

/// `vitest-evals` `NormalizedError`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranscriptError {
    /// Human-readable message.
    pub message: String,
    /// Error type name.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// Extra fields (`catchall`).
    #[serde(flatten)]
    pub extra: JsonObject,
}

/// `SimpleHarnessResult`, the lightweight `createHarness` return shape.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SimpleHarnessResult {
    /// Harness output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<JsonValue>,
    /// Ordered transcript events; mutually exclusive with `messages`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<TranscriptEvent>>,
    /// `vitest-evals` message transport inputs; mutually exclusive with `events`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<JsonValue>>,
    /// Usage summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageSummary>,
    /// Timing summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timings: Option<TimingSummary>,
    /// Extra metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// Artifacts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<JsonObject>,
    /// Normalized errors.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<JsonObject>>,
    /// `top-level toolCalls` is rejected by `normalizeHarnessRun`; kept so the check can run.
    #[serde(skip_serializing_if = "Option::is_none", rename = "toolCalls")]
    pub tool_calls: Option<Vec<JsonValue>>,
}

/// `vitest-evals` `NormalizedSession`.
pub type NormalizedSession = crate::vitest_report::NormalizedSession;

/// `vitest-evals` `HarnessRun`, produced by [`normalize_harness_run`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HarnessRun {
    /// Session.
    pub session: NormalizedSession,
    /// Output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<JsonValue>,
    /// Usage.
    pub usage: UsageSummary,
    /// Timings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timings: Option<TimingSummary>,
    /// Artifacts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<JsonObject>,
    /// Traces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traces: Option<Vec<JsonValue>>,
    /// Errors.
    pub errors: Vec<JsonObject>,
}

/// Error from [`normalize_harness_run`], the original's `TypeError`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizeError(pub String);

impl std::fmt::Display for NormalizeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for NormalizeError {}

/// `vitest-evals` `normalizeRecord`: a JSON object, every value recursively JSON-normalized; `{}` for non-objects.
#[must_use]
pub fn normalize_record(value: &JsonValue) -> JsonObject {
    match value.as_object() {
        Some(object) => object.clone(),
        None => JsonObject::new(),
    }
}

/// `vitest-evals` `toJsonValue`.
///
/// In TypeScript this drops `undefined`, functions and cycles and converts `Date`s; in Rust the
/// input is already a `JsonValue`, so it is total and the value passes through. `null` in an array
/// stays `null`, and `null` object values stay; absent keys stay absent.
#[must_use]
pub fn to_json_value(value: &JsonValue) -> JsonValue {
    value.clone()
}

/// `vitest-evals` `normalizeMetadata`: `normalizeRecord`, `undefined` when empty.
#[must_use]
pub fn normalize_metadata(value: &JsonValue) -> Option<JsonObject> {
    let normalized = normalize_record(value);
    (!normalized.is_empty()).then_some(normalized)
}

/// `vitest-evals` `normalizeHarnessRun`, for results that are not already a full `HarnessRun`.
///
/// The `isHarnessRun` branch (returning an existing run, merging `context.artifacts`) and
/// `createHarness`'s error wrapping are part of the `vitest-evals` framework and are not ported;
/// this ports the `SimpleHarnessResult` -> `HarnessRun` normalization. Requires non-empty ordered
/// transcript events; rejects top-level `toolCalls`.
pub fn normalize_harness_run(result: &SimpleHarnessResult) -> Result<HarnessRun, NormalizeError> {
    if result.tool_calls.is_some() {
        return Err(NormalizeError(
            "createHarness results do not accept top-level toolCalls. Return ordered session events with type: \"tool_call\" and type: \"tool_result\" entries instead.".to_string(),
        ));
    }
    let events = match (&result.events, &result.messages) {
        (Some(events), _) => events.clone(),
        (None, Some(messages)) => messages_to_transcript_events(messages)?,
        _ => {
            return Err(NormalizeError(
                "createHarness results must include ordered events or messages. Return a full HarnessRun or a lightweight result with events/messages.".to_string(),
            ));
        }
    };
    if events.is_empty() {
        return Err(NormalizeError(
            "createHarness results must include at least one transcript event. Return ordered events or message transport inputs that normalize into events.".to_string(),
        ));
    }
    let usage = result.usage.clone().unwrap_or_default();
    let metadata = result
        .metadata
        .as_ref()
        .and_then(|value| normalize_metadata(&JsonValue::Object(value.clone())));
    // `normalizeMergedArtifacts(context?.artifacts, result.artifacts)`; no context here.
    let artifacts = match &result.artifacts {
        Some(artifacts) if !artifacts.is_empty() => Some(artifacts.clone()),
        _ => None,
    };
    Ok(HarnessRun {
        session: NormalizedSession {
            events: events.iter().map(transcript_event_to_json).collect(),
            provider: usage.provider.clone(),
            model: usage.model.clone(),
            metadata,
        },
        output: result.output.clone(),
        usage,
        timings: result.timings.clone(),
        artifacts,
        // `normalizeSimpleTraces`; traces are `unknown` JSON upstream, validated by the schema later.
        traces: None,
        errors: result.errors.clone().unwrap_or_default(),
    })
}

/// `vitest-evals` `messagesToTranscriptEvents`: message-transport JSON -> ordered `TranscriptEvent`s.
pub fn messages_to_transcript_events(
    messages: &[JsonValue],
) -> Result<Vec<TranscriptEvent>, NormalizeError> {
    let mut events: Vec<TranscriptEvent> = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        let Some(object) = message.as_object() else {
            continue;
        };
        let role = object
            .get("role")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let metadata = json_object(object.get("metadata"));
        if role == "tool" {
            if let Some(part_events) = content_part_events(message)? {
                events.extend(part_events);
                continue;
            }
            let Some(tool_call_id) = object.get("toolCallId").and_then(JsonValue::as_str) else {
                return Err(NormalizeError(
                    "Tool result messages must include toolCallId.".to_string(),
                ));
            };
            events.push(TranscriptEvent::ToolResult {
                tool_call_id: tool_call_id.to_string(),
                name: object
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
                    .filter(|name| !name.is_empty()),
                content: object
                    .get("content")
                    .cloned()
                    .filter(|_| object.contains_key("content")),
                error: object
                    .get("error")
                    .and_then(|value| json_object(Some(value)))
                    .map(|extra| TranscriptError {
                        message: extra
                            .get("message")
                            .and_then(JsonValue::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        kind: extra
                            .get("type")
                            .and_then(JsonValue::as_str)
                            .map(str::to_string),
                        extra: {
                            let mut rest = extra.clone();
                            rest.remove("message");
                            rest.remove("type");
                            rest
                        },
                    }),
                started_at: truthy_string(object.get("startedAt")),
                finished_at: truthy_string(object.get("finishedAt")),
                duration_ms: finite(object.get("durationMs")),
                metadata,
            });
            continue;
        }
        let part_events = if role == "assistant" {
            content_part_events(message)?
        } else {
            None
        };
        let part_events_have_tool_calls = part_events.as_ref().is_some_and(|events| {
            events
                .iter()
                .any(|event| matches!(event, TranscriptEvent::ToolCall { .. }))
        });
        match part_events {
            Some(part_events) => events.extend(part_events),
            None => {
                if object.contains_key("content") {
                    events.push(TranscriptEvent::Message {
                        role: transcript_role(role)?,
                        content: object.get("content").cloned(),
                        metadata,
                    });
                }
            }
        }
        if role != "assistant" {
            continue;
        }
        if part_events_have_tool_calls {
            if object
                .get("toolCalls")
                .and_then(JsonValue::as_array)
                .is_some_and(|calls| !calls.is_empty())
            {
                return Err(NormalizeError(
                    "Assistant messages must not mix tool-call content parts with toolCalls."
                        .to_string(),
                ));
            }
            continue;
        }
        let message_tool_calls = object
            .get("toolCalls")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::to_vec)
            .unwrap_or_default();
        for (tool_index, tool_call) in message_tool_calls.iter().enumerate() {
            let raw = tool_call.as_object();
            // `hasOwnProperty("result") || hasOwnProperty("error")`.
            if raw.is_some_and(|call| call.contains_key("result") || call.contains_key("error")) {
                return Err(NormalizeError(
                    "Assistant tool calls must use separate tool result messages.".to_string(),
                ));
            }
            let name = raw
                .and_then(|call| call.get("name"))
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            if name.is_empty() {
                return Err(NormalizeError(
                    "Assistant tool calls must include name.".to_string(),
                ));
            }
            let id = raw
                .and_then(|call| call.get("id"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("message-{message_index}:tool-call-{tool_index}"));
            let arguments = raw
                .and_then(|call| call.get("arguments"))
                .and_then(|value| json_object(Some(value)));
            events.push(TranscriptEvent::ToolCall {
                id,
                name: name.to_string(),
                arguments,
                started_at: raw.and_then(|call| truthy_string(call.get("startedAt"))),
                finished_at: raw.and_then(|call| truthy_string(call.get("finishedAt"))),
                duration_ms: raw.and_then(|call| finite(call.get("durationMs"))),
                metadata: raw.and_then(|call| json_object(call.get("metadata"))),
            });
        }
    }
    Ok(events)
}

/// `contentPartEvents`; `None` when `message.content` is not an array.
fn content_part_events(
    message: &JsonValue,
) -> Result<Option<Vec<TranscriptEvent>>, NormalizeError> {
    let Some(object) = message.as_object() else {
        return Ok(None);
    };
    let Some(parts) = object.get("content").and_then(JsonValue::as_array) else {
        return Ok(None);
    };
    let role = object
        .get("role")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let mut events: Vec<TranscriptEvent> = Vec::new();
    for part in parts {
        let Some(part_object) = part.as_object() else {
            continue;
        };
        let Some(part_type) = part_object.get("type").and_then(JsonValue::as_str) else {
            continue;
        };
        match part_type {
            "text" => {
                let Some(text) = part_object.get("text").and_then(JsonValue::as_str) else {
                    continue;
                };
                if role == "tool" {
                    return Err(NormalizeError(
                        "Text content parts require message role.".to_string(),
                    ));
                }
                events.push(TranscriptEvent::Message {
                    role: transcript_role(role)?,
                    content: Some(JsonValue::String(text.to_string())),
                    metadata: json_object(object.get("metadata")),
                });
            }
            "tool-call" => {
                let tool_call_id = part_object.get("toolCallId").and_then(JsonValue::as_str);
                let tool_name = part_object.get("toolName").and_then(JsonValue::as_str);
                let (Some(tool_call_id), Some(tool_name)) = (tool_call_id, tool_name) else {
                    return Err(NormalizeError(
                        "Tool-call content parts require assistant role, toolCallId, and toolName."
                            .to_string(),
                    ));
                };
                if role != "assistant" {
                    return Err(NormalizeError(
                        "Tool-call content parts require assistant role, toolCallId, and toolName."
                            .to_string(),
                    ));
                }
                events.push(TranscriptEvent::ToolCall {
                    id: tool_call_id.to_string(),
                    name: tool_name.to_string(),
                    arguments: part_object
                        .get("input")
                        .and_then(|value| json_object(Some(value))),
                    started_at: json_time_string(part_object.get("startedAt")),
                    finished_at: json_time_string(part_object.get("finishedAt")),
                    duration_ms: json_time_number(part_object.get("durationMs")),
                    metadata: json_object(part_object.get("metadata")),
                });
            }
            "tool-result" => {
                if role != "tool"
                    || part_object
                        .get("toolCallId")
                        .and_then(JsonValue::as_str)
                        .is_none()
                {
                    return Err(NormalizeError(
                        "Tool-result content parts require tool role and toolCallId.".to_string(),
                    ));
                }
                if object.contains_key("toolCallId") {
                    return Err(NormalizeError(
                        "Tool-result content parts must not include top-level toolCallId."
                            .to_string(),
                    ));
                }
                let tool_call_id = part_object
                    .get("toolCallId")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                events.push(TranscriptEvent::ToolResult {
                    tool_call_id: tool_call_id.to_string(),
                    name: part_object
                        .get("toolName")
                        .and_then(JsonValue::as_str)
                        .map(str::to_string),
                    content: part_object.get("output").cloned(),
                    error: part_object
                        .get("error")
                        .and_then(|value| json_object(Some(value)))
                        .map(|extra| TranscriptError {
                            message: extra
                                .get("message")
                                .and_then(JsonValue::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            kind: extra
                                .get("type")
                                .and_then(JsonValue::as_str)
                                .map(str::to_string),
                            extra: {
                                let mut rest = extra.clone();
                                rest.remove("message");
                                rest.remove("type");
                                rest
                            },
                        }),
                    started_at: json_time_string(part_object.get("startedAt")),
                    finished_at: json_time_string(part_object.get("finishedAt")),
                    duration_ms: json_time_number(part_object.get("durationMs")),
                    metadata: json_object(part_object.get("metadata")),
                });
            }
            _ => {
                return Err(NormalizeError(
                    "Message content parts must use the harness message contract.".to_string(),
                ));
            }
        }
    }
    Ok(Some(events))
}

fn transcript_role(role: &str) -> Result<TranscriptRole, NormalizeError> {
    match role {
        "system" => Ok(TranscriptRole::System),
        "user" => Ok(TranscriptRole::User),
        "assistant" => Ok(TranscriptRole::Assistant),
        other => Err(NormalizeError(format!("Unknown message role: {other}"))),
    }
}

fn json_object(value: Option<&JsonValue>) -> Option<JsonObject> {
    match value {
        Some(JsonValue::Object(object)) => Some(object.clone()),
        _ => None,
    }
}

fn truthy_string(value: Option<&JsonValue>) -> Option<String> {
    value
        .and_then(JsonValue::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn json_time_string(value: Option<&JsonValue>) -> Option<String> {
    value.and_then(JsonValue::as_str).map(str::to_string)
}

fn json_time_number(value: Option<&JsonValue>) -> Option<f64> {
    match value {
        Some(JsonValue::Number(number)) => Some(number.get()),
        _ => None,
    }
}

fn finite(value: Option<&JsonValue>) -> Option<f64> {
    match value {
        Some(JsonValue::Number(number)) => Some(number.get()),
        _ => None,
    }
}

fn transcript_event_to_json(event: &TranscriptEvent) -> JsonValue {
    serde_json::to_value(event)
        .map(JsonValue::from)
        .unwrap_or(JsonValue::Null)
}

/// `DpiCodingAgentInput`: a prompt, or a sequence of prompt/reload steps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DpiCodingAgentInput {
    /// A single prompt, `string`.
    Prompt(String),
    /// Steps; `reload` reloads extensions/resources between prompts.
    Steps(Vec<DpiCodingAgentStep>),
}

/// One `DpiCodingAgentInput` step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DpiCodingAgentStep {
    /// `{ type: "prompt", content }`.
    Prompt {
        /// Prompt content.
        content: String,
    },
    /// `{ type: "reload" }`.
    Reload,
}

impl From<String> for DpiCodingAgentInput {
    fn from(value: String) -> Self {
        Self::Prompt(value)
    }
}

/// `DpiCodingAgentModelSelection`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DpiCodingAgentModelSelection {
    /// Provider id.
    pub provider: String,
    /// Model id.
    pub id: String,
}

/// `DpiCodingAgentHarnessOptions`.
///
/// Fields mirror `harness.ts`. `noTools`/`tools` map to `dpi-coding-agent`'s `NoTools` /
/// `CreateAgentSessionOptions.tools`; **`customTools` has no Rust counterpart** in
/// `dpi-coding-agent` and is omitted (see docs/GAPS.md). The struct is data only; building a
/// harness from it is not ported (no `vitest-evals` `Harness`).
#[derive(Clone, Default)]
pub struct DpiCodingAgentHarnessOptions {
    /// `name`, default `"dpi-coding-agent"`.
    pub name: Option<String>,
    /// `model`.
    pub model: Option<DpiCodingAgentModelSelection>,
    /// `noTools`.
    pub no_tools: Option<dpi_coding_agent::core::sdk::NoTools>,
    /// `tools`.
    pub tools: Option<Vec<String>>,
    /// `workspaceFiles`, fixture files seeded into the workspace (mode 0o600).
    pub workspace_files: Option<BTreeMap<String, String>>,
    /// `transformSystemPrompt`.
    pub transform_system_prompt: Option<std::sync::Arc<dyn Fn(String) -> String + Send + Sync>>,
    /// `expectedPiDocumentation`.
    pub expected_pi_documentation: Option<bool>,
}

/// `DpiRunDiagnostics`.
#[derive(Clone, Debug, PartialEq)]
pub struct DpiRunDiagnostics {
    /// Ordered transcript events.
    pub events: Vec<TranscriptEvent>,
    /// Extra metadata (`systemPromptSha256`).
    pub metadata: JsonObject,
    /// Usage summary.
    pub usage: UsageSummary,
}

/// Environment a `DpiCodingAgentHarnessOptions` run reads; `DPI_PROVIDER` / `DPI_MODEL` defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelSelectionEnvironment {
    /// `DPI_PROVIDER`.
    pub dpi_provider: Option<String>,
    /// `DPI_MODEL`.
    pub dpi_model: Option<String>,
}

/// `resolveModelSelection`.
///
/// Explicit selection wins; otherwise `DPI_PROVIDER` + `DPI_MODEL`; both parts are trimmed; both
/// provider and model are required.
pub fn resolve_model_selection(
    explicit_model: Option<&DpiCodingAgentModelSelection>,
    environment: &ModelSelectionEnvironment,
) -> Result<DpiCodingAgentModelSelection, HarnessError> {
    let provider = explicit_model
        .map(|model| model.provider.as_str())
        .or(environment.dpi_provider.as_deref())
        .map(str::trim)
        .filter(|provider| !provider.is_empty());
    let id = explicit_model
        .map(|model| model.id.as_str())
        .or(environment.dpi_model.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty());
    match (provider, id) {
        (Some(provider), Some(id)) => Ok(DpiCodingAgentModelSelection {
            provider: provider.to_string(),
            id: id.to_string(),
        }),
        _ => Err(HarnessError(
            "Select a harness model explicitly or set both DPI_PROVIDER and DPI_MODEL as defaults."
                .to_string(),
        )),
    }
}

/// Error from pure harness helpers, the original's `Error`/`TypeError`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessError(pub String);

impl std::fmt::Display for HarnessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for HarnessError {}

/// A `DPI_EVAL_SANDBOX_UID` / `DPI_EVAL_SANDBOX_GID` pair, `SandboxIdentity`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SandboxIdentity {
    /// uid.
    pub uid: u64,
    /// gid.
    pub gid: u64,
}

/// `resolveSandboxIdentity`, reading the process environment.
///
/// Both unset -> `None`; one set without the other -> error; each must be a positive safe integer.
pub fn resolve_sandbox_identity() -> Result<Option<SandboxIdentity>, HarnessError> {
    let uid = parse_sandbox_id(
        "DPI_EVAL_SANDBOX_UID",
        std::env::var("DPI_EVAL_SANDBOX_UID").ok().as_deref(),
    )?;
    let gid = parse_sandbox_id(
        "DPI_EVAL_SANDBOX_GID",
        std::env::var("DPI_EVAL_SANDBOX_GID").ok().as_deref(),
    )?;
    sandbox_identity_from_parts(uid, gid)
}

/// `resolveSandboxIdentity` over explicit values (the environment read factored out).
pub fn sandbox_identity_from_parts(
    uid: Option<u64>,
    gid: Option<u64>,
) -> Result<Option<SandboxIdentity>, HarnessError> {
    match (uid, gid) {
        (None, None) => Ok(None),
        (Some(uid), Some(gid)) => Ok(Some(SandboxIdentity { uid, gid })),
        _ => Err(HarnessError(
            "Set both DPI_EVAL_SANDBOX_UID and DPI_EVAL_SANDBOX_GID, or neither.".to_string(),
        )),
    }
}

/// `parseSandboxId`: `undefined` -> `None`, else a positive safe integer (JS `Number` semantics).
fn parse_sandbox_id(name: &str, value: Option<&str>) -> Result<Option<u64>, HarnessError> {
    let Some(value) = value else { return Ok(None) };
    // JS `Number(value)`: whitespace trimmed, empty string is `0`, then `Number.isSafeInteger(id) && id >= 1`.
    let parsed = js_number(value);
    match parsed {
        Some(id) if (1.0..=9_007_199_254_740_991.0).contains(&id) && id.fract() == 0.0 => {
            Ok(Some(id as u64))
        }
        _ => Err(HarnessError(format!("{name} must be a positive integer."))),
    }
}

/// JS `Number(string)`; `None` for `NaN`. Empty -> `0`, hex/octal/binary integer prefixes, `Infinity`.
pub(crate) fn js_number(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    // `Number("Infinity")`, `Number("-Infinity")`, `Number("+Infinity")`.
    match trimmed {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    // `0x`/`0X`, `0o`/`0O`, `0b`/`0B` integer prefixes, with an optional leading sign.
    let (sign, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(rest) = digits.strip_prefix(prefix) {
            if rest.is_empty() || !rest.chars().all(|c| c.is_digit(radix)) {
                return None;
            }
            return i128::from_str_radix(rest, radix)
                .ok()
                .map(|value| sign * value as f64);
        }
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())
}

/// Environment-variable changes for `applyIsolatedEnvironment`, computed purely.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IsolatedEnvironment {
    /// `DPI_EVAL_*` variables to remove (snapshot values restored by `restores`).
    pub remove: Vec<String>,
    /// Variables to set (`HOME`, `USERPROFILE`, `DPI_CODING_AGENT_DIR`).
    pub set: Vec<(String, String)>,
    /// What restore needs: `(name, previous)`, `None` previous means remove again.
    pub restores: Vec<(String, Option<String>)>,
}

/// `applyIsolatedEnvironment`, as a change plan over `current` (the whole process environment).
///
/// Order matches the original: every `DPI_EVAL_*` variable is removed first, then the overrides are
/// applied; `restores` reconstructs the original state. Rust 2024 makes `std::env::set_var`
/// `unsafe`, and this crate denies `unsafe`, so the caller applies `remove`/`set` and reverses with
/// `restores` itself.
#[must_use]
pub fn isolated_environment(
    current: &BTreeMap<String, String>,
    home: &str,
    agent_dir: &str,
) -> IsolatedEnvironment {
    let overrides = [
        ("HOME", home),
        ("USERPROFILE", home),
        ("DPI_CODING_AGENT_DIR", agent_dir),
    ];
    let mut plan = IsolatedEnvironment::default();
    for name in current.keys() {
        if name.starts_with("DPI_EVAL_") {
            plan.remove.push(name.clone());
            plan.restores
                .push((name.clone(), current.get(name).cloned()));
        }
    }
    for (name, value) in overrides {
        if !plan.restores.iter().any(|(restored, _)| restored == name) {
            plan.restores
                .push((name.to_string(), current.get(name).cloned()));
        }
        plan.set.push((name.to_string(), value.to_string()));
    }
    plan
}

/// `toTranscriptEvents`, `AgentSession.messages` -> ordered `vitest-evals` transcript events.
///
/// Only `user`, `assistant`, and `toolResult` roles produce events; `system` and custom roles are
/// skipped. Assistant `toolCall` blocks become `tool_call` events; `contentText` joins text blocks.
#[must_use]
pub fn to_transcript_events(messages: &[AgentMessage]) -> Vec<TranscriptEvent> {
    let mut events: Vec<TranscriptEvent> = Vec::new();
    for message in messages {
        let AgentMessage::Llm(message) = message else {
            continue;
        };
        match message {
            Message::User(user) => {
                events.push(TranscriptEvent::Message {
                    role: TranscriptRole::User,
                    content: Some(JsonValue::String(user_content_text(&user.content))),
                    metadata: None,
                });
            }
            Message::Assistant(assistant) => {
                let text = assistant_text(&assistant.content);
                if !text.is_empty() {
                    events.push(TranscriptEvent::Message {
                        role: TranscriptRole::Assistant,
                        content: Some(JsonValue::String(text)),
                        metadata: None,
                    });
                }
                for part in &assistant.content {
                    let AssistantContent::ToolCall(call) = part else {
                        continue;
                    };
                    events.push(TranscriptEvent::ToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: Some(normalize_record(&JsonValue::Object(
                            call.arguments.clone(),
                        ))),
                        started_at: None,
                        finished_at: None,
                        duration_ms: None,
                        metadata: None,
                    });
                }
            }
            Message::ToolResult(result) => {
                let text = user_blocks_text(&result.content);
                let all_text = result
                    .content
                    .iter()
                    .all(|part| matches!(part, UserContentBlock::Text(_)));
                let content = if all_text {
                    JsonValue::String(text.clone())
                } else {
                    // `toJsonValue(message.content)`.
                    serde_json::to_value(&result.content)
                        .map(JsonValue::from)
                        .unwrap_or(JsonValue::Null)
                };
                events.push(TranscriptEvent::ToolResult {
                    tool_call_id: result.tool_call_id.clone(),
                    name: Some(result.tool_name.clone()),
                    content: Some(content),
                    error: result.is_error.then(|| TranscriptError {
                        message: if text.is_empty() {
                            "Tool failed".to_string()
                        } else {
                            text.clone()
                        },
                        kind: None,
                        extra: JsonObject::new(),
                    }),
                    started_at: None,
                    finished_at: None,
                    duration_ms: None,
                    metadata: None,
                });
            }
            Message::System(_) => {}
        }
    }
    events
}

/// `contentText` for `UserContent`.
fn user_content_text(content: &UserContent) -> String {
    match content {
        UserContent::Text(text) => text.clone(),
        UserContent::Blocks(blocks) => user_blocks_text(blocks),
    }
}

fn user_blocks_text(blocks: &[UserContentBlock]) -> String {
    let blocks: Vec<ContentBlock> = blocks
        .iter()
        .map(|block| match block {
            UserContentBlock::Text(text) => ContentBlock::Text(text.text.clone()),
            UserContentBlock::Image(_) => ContentBlock::Other,
        })
        .collect();
    content_text(&blocks)
}

fn assistant_text(content: &[AssistantContent]) -> String {
    let blocks: Vec<ContentBlock> = content
        .iter()
        .map(|part| match part {
            AssistantContent::Text(text) => ContentBlock::Text(text.text.clone()),
            AssistantContent::Thinking(_) | AssistantContent::ToolCall(_) => ContentBlock::Other,
        })
        .collect();
    content_text(&blocks)
}

/// `seedWorkspace`: write fixture files, rejecting absolute or escaping names; `mode 0o600`.
pub fn seed_workspace(
    workspace: &Path,
    files: Option<&BTreeMap<String, String>>,
) -> Result<(), HarnessError> {
    let workspace = resolve_lexically(workspace, "");
    for (name, content) in files.cloned().unwrap_or_default() {
        // Trust boundary: fixture paths are caller data; reject absolute + escaping names.
        if name.is_empty() || Path::new(&name).is_absolute() {
            return Err(HarnessError(format!(
                "Invalid workspace fixture path: {name}"
            )));
        }
        let path = resolve_lexically(&workspace, &name);
        if !path.starts_with(&workspace) {
            return Err(HarnessError(format!(
                "Workspace fixture escapes the workspace: {name}"
            )));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| HarnessError(error.to_string()))?;
        }
        std::fs::write(&path, content).map_err(|error| HarnessError(error.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| HarnessError(error.to_string()))?;
        }
    }
    Ok(())
}

/// `node:path.resolve`, lexical only (no filesystem access); `..` pops, `.` is dropped.
fn resolve_lexically(base: &Path, name: &str) -> PathBuf {
    let joined = if name.is_empty() {
        base.to_path_buf()
    } else if Path::new(name).is_absolute() {
        PathBuf::from(name)
    } else {
        base.join(name)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `verifySystemPrompt`.
///
/// `expectedPiDocumentation === undefined` -> return as-is. Otherwise require `\n<rules>\n`, and
/// require `\n<docs>\ndpi documentation (read only` presence to equal `expectedPiDocumentation`.
pub fn verify_system_prompt(
    system_prompt: &str,
    name: &str,
    expected_pi_documentation: Option<bool>,
) -> Result<String, HarnessError> {
    let Some(expected_pi_documentation) = expected_pi_documentation else {
        return Ok(system_prompt.to_string());
    };
    if !system_prompt.contains("\n<rules>\n") {
        return Err(HarnessError(format!(
            "dpi system prompt lost its rules in the {name} eval variant."
        )));
    }
    let has_documentation = system_prompt.contains("\n<docs>\ndpi documentation (read only");
    if has_documentation != expected_pi_documentation {
        return Err(HarnessError(format!(
            "dpi system prompt does not match the {name} eval variant."
        )));
    }
    Ok(system_prompt.to_string())
}

/// Documentation evals intentionally exclude shell and unrestricted network tools.
pub const DOCUMENTATION_EVAL_TOOLS: [&str; 6] = ["read", "write", "edit", "grep", "find", "ls"];

/// `resolveDocumentationVariant`, `value ?? DPI_EVAL_VARIANT`.
pub fn resolve_documentation_variant(
    value: Option<&str>,
) -> Result<DocumentationVariant, HarnessError> {
    let owned;
    let value = match value {
        Some(value) => Some(value),
        None => {
            owned = std::env::var("DPI_EVAL_VARIANT").ok();
            owned.as_deref()
        }
    };
    match value {
        Some("without_docs") => Ok(DocumentationVariant::WithoutDocs),
        Some("with_docs") => Ok(DocumentationVariant::WithDocs),
        _ => Err(HarnessError(
            "DPI_EVAL_VARIANT must be \"without_docs\" or \"with_docs\".".to_string(),
        )),
    }
}

/// `excludePiDocumentation`: strip the `<docs>...</docs>` section from a dpi system prompt.
///
/// Requires `\n<docs>\n`, `\n</docs>`, and a `\n<cwd>\n` section after the docs; fails closed.
pub fn exclude_pi_documentation(default_prompt: &str) -> Result<String, HarnessError> {
    let documentation_start_marker = "\n<docs>\n";
    let documentation_end_marker = "\n</docs>";
    let documentation_start = default_prompt
        .find(documentation_start_marker)
        .ok_or_else(|| {
            HarnessError("Default dpi system prompt has no dpi documentation section.".to_string())
        })?;
    let documentation_end = default_prompt[documentation_start..]
        .find(documentation_end_marker)
        .map(|offset| documentation_start + offset)
        .ok_or_else(|| {
            HarnessError(
                "Default dpi system prompt has no complete dpi documentation section.".to_string(),
            )
        })?;
    let cwd_start = default_prompt.rfind("\n<cwd>\n");
    if cwd_start.is_none_or(|cwd_start| cwd_start < documentation_end) {
        return Err(HarnessError(
            "Default dpi system prompt has no working-directory section.".to_string(),
        ));
    }
    let mut result = String::with_capacity(default_prompt.len());
    result.push_str(&default_prompt[..documentation_start]);
    result.push_str(&default_prompt[documentation_end + documentation_end_marker.len()..]);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ported from packages/evals/test/harness.test.ts.
    #[test]
    fn resolve_model_selection_prefers_explicit_model() {
        let env = ModelSelectionEnvironment {
            dpi_provider: Some("openai-codex".to_string()),
            dpi_model: Some("gpt-5.6-sol".to_string()),
        };
        let explicit = DpiCodingAgentModelSelection {
            provider: "anthropic".to_string(),
            id: "claude-opus-4-6".to_string(),
        };
        assert_eq!(
            resolve_model_selection(Some(&explicit), &env).unwrap(),
            DpiCodingAgentModelSelection {
                provider: "anthropic".to_string(),
                id: "claude-opus-4-6".to_string()
            }
        );
    }

    #[test]
    fn resolve_model_selection_uses_trimmed_environment_defaults() {
        let env = ModelSelectionEnvironment {
            dpi_provider: Some(" openai-codex ".to_string()),
            dpi_model: Some(" gpt-5.6-sol ".to_string()),
        };
        assert_eq!(
            resolve_model_selection(None, &env).unwrap(),
            DpiCodingAgentModelSelection {
                provider: "openai-codex".to_string(),
                id: "gpt-5.6-sol".to_string()
            }
        );
    }

    #[test]
    fn resolve_model_selection_rejects_incomplete_selection() {
        let cases = [
            ModelSelectionEnvironment::default(),
            ModelSelectionEnvironment {
                dpi_provider: Some("openai-codex".to_string()),
                dpi_model: None,
            },
            ModelSelectionEnvironment {
                dpi_provider: None,
                dpi_model: Some("gpt-5.6-sol".to_string()),
            },
        ];
        for env in cases {
            assert!(resolve_model_selection(None, &env).is_err());
        }
    }

    #[test]
    fn isolated_environment_removes_runner_metadata_and_restores() {
        let mut current = BTreeMap::new();
        current.insert("DPI_EVAL_VARIANT".to_string(), "with_docs".to_string());
        current.insert(
            "DPI_EVAL_ARTIFACT_DIR".to_string(),
            "/tmp/artifacts".to_string(),
        );
        current.insert("HOME".to_string(), "/home/user".to_string());
        let plan = isolated_environment(&current, "/tmp/eval-home", "/tmp/eval-agent");
        assert!(plan.remove.contains(&"DPI_EVAL_VARIANT".to_string()));
        assert!(plan.remove.contains(&"DPI_EVAL_ARTIFACT_DIR".to_string()));
        assert!(!plan.remove.contains(&"HOME".to_string()));
        assert!(
            plan.set
                .contains(&("HOME".to_string(), "/tmp/eval-home".to_string()))
        );
        assert!(plan.set.contains(&(
            "DPI_CODING_AGENT_DIR".to_string(),
            "/tmp/eval-agent".to_string()
        )));
        // restore
        assert!(plan.restores.contains(&(
            "DPI_EVAL_VARIANT".to_string(),
            Some("with_docs".to_string())
        )));
        assert!(
            plan.restores
                .contains(&("HOME".to_string(), Some("/home/user".to_string())))
        );
        assert!(
            plan.restores
                .contains(&("DPI_CODING_AGENT_DIR".to_string(), None))
        );
    }

    fn documentation_variant_prompt() -> String {
        "\n<docs>\ndpi documentation (read only)\n\ndocs/models.md\nPi docs\n</docs>\n\n<rules>\nrules\n</rules>\n\n<cwd>\n/workspace\n</cwd>".to_string()
    }

    #[test]
    fn resolve_documentation_variant_accepts_both_variants_and_rejects_others() {
        assert_eq!(
            resolve_documentation_variant(Some("without_docs")).unwrap(),
            DocumentationVariant::WithoutDocs
        );
        assert_eq!(
            resolve_documentation_variant(Some("with_docs")).unwrap(),
            DocumentationVariant::WithDocs
        );
        assert!(resolve_documentation_variant(Some("other")).is_err());
        assert!(resolve_documentation_variant(Some("")).is_err());
    }

    #[test]
    fn exclude_pi_documentation_strips_only_the_docs_section() {
        let prompt = documentation_variant_prompt();
        let stripped = exclude_pi_documentation(&prompt).unwrap();
        assert!(stripped.contains("\n<rules>\n"));
        assert!(stripped.contains("\n<cwd>\n/workspace\n</cwd>"));
        assert!(!stripped.contains("<docs>"));
        assert!(!stripped.contains("dpi documentation"));
        assert!(!stripped.contains("docs/models.md"));
    }

    #[test]
    fn verify_system_prompt_checks_documentation_presence() {
        let prompt = documentation_variant_prompt();
        let stripped = exclude_pi_documentation(&prompt).unwrap();
        assert_eq!(
            verify_system_prompt(&stripped, "without_docs", Some(false)).unwrap(),
            stripped
        );
        assert!(verify_system_prompt(&prompt, "without_docs", Some(false)).is_err());
        assert_eq!(
            verify_system_prompt("anything", "x", None).unwrap(),
            "anything"
        );
        // lost rules
        let no_rules = "\n<docs>\ndpi documentation (read only\n</docs>";
        assert!(verify_system_prompt(no_rules, "with_docs", Some(true)).is_err());
    }

    #[test]
    fn exclude_pi_documentation_fails_closed_when_markers_are_missing() {
        assert!(exclude_pi_documentation("Instructions").is_err());
        assert!(exclude_pi_documentation("\n<docs>\ndpi documentation\n</docs>").is_err());
    }

    #[test]
    fn sandbox_identity_requires_both_positive_integers() {
        assert_eq!(sandbox_identity_from_parts(None, None).unwrap(), None);
        assert_eq!(
            sandbox_identity_from_parts(Some(65532), Some(65532)).unwrap(),
            Some(SandboxIdentity {
                uid: 65532,
                gid: 65532
            })
        );
        assert!(sandbox_identity_from_parts(Some(65532), None).is_err());
        assert!(sandbox_identity_from_parts(None, Some(65532)).is_err());
    }

    #[test]
    fn parse_sandbox_id_requires_positive_safe_integer() {
        assert_eq!(parse_sandbox_id("X", None).unwrap(), None);
        assert_eq!(parse_sandbox_id("X", Some("65532")).unwrap(), Some(65532));
        assert!(parse_sandbox_id("X", Some("0")).is_err());
        assert!(parse_sandbox_id("X", Some("-1")).is_err());
        assert!(parse_sandbox_id("X", Some("1.5")).is_err());
        assert!(parse_sandbox_id("X", Some("abc")).is_err());
    }

    #[test]
    fn seed_workspace_writes_files_and_rejects_escapes() {
        let root = std::env::temp_dir().join(format!("dpi-eval-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut files = BTreeMap::new();
        files.insert("a.txt".to_string(), "hello".to_string());
        files.insert("nested/dir/b.txt".to_string(), "world".to_string());
        seed_workspace(&workspace, Some(&files)).unwrap();
        assert_eq!(
            std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("nested/dir/b.txt")).unwrap(),
            "world"
        );
        // escaping
        let mut bad = BTreeMap::new();
        bad.insert("../evil".to_string(), "x".to_string());
        assert!(seed_workspace(&workspace, Some(&bad)).is_err());
        let mut bad = BTreeMap::new();
        bad.insert("a/../../evil".to_string(), "x".to_string());
        assert!(seed_workspace(&workspace, Some(&bad)).is_err());
        let mut bad = BTreeMap::new();
        bad.insert("/abs".to_string(), "x".to_string());
        assert!(seed_workspace(&workspace, Some(&bad)).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn normalize_record_returns_object_or_empty() {
        assert!(normalize_record(&JsonValue::Null).is_empty());
        assert!(normalize_record(&JsonValue::from(1.0)).is_empty());
        let object = serde_json::from_str::<JsonValue>(r#"{"a":1,"b":{"c":2}}"#).unwrap();
        assert_eq!(normalize_record(&object).len(), 2);
    }

    #[test]
    fn documentation_eval_tools_are_read_write_edit_grep_find_ls() {
        assert_eq!(
            DOCUMENTATION_EVAL_TOOLS,
            ["read", "write", "edit", "grep", "find", "ls"]
        );
    }

    #[test]
    fn normalize_harness_run_requires_events_and_rejects_tool_calls() {
        let err = normalize_harness_run(&SimpleHarnessResult::default()).unwrap_err();
        assert!(err.0.contains("events or messages"), "{err}");
        let with_tool_calls = SimpleHarnessResult {
            events: Some(vec![TranscriptEvent::Message {
                role: TranscriptRole::User,
                content: Some(JsonValue::String("hi".to_string())),
                metadata: None,
            }]),
            tool_calls: Some(vec![]),
            ..SimpleHarnessResult::default()
        };
        assert!(
            normalize_harness_run(&with_tool_calls)
                .unwrap_err()
                .0
                .contains("toolCalls")
        );
    }
}

#[cfg(test)]
mod transcript_tests {
    use super::*;
    use dpi_ai_core::content::{TextContent, ToolCall, ToolCallKind};
    use dpi_ai_core::message::{
        AssistantMessage, AssistantRole, ToolResultMessage, ToolResultRole,
    };
    use dpi_ai_core::{Api, Extra, JsNumber, ProviderId};

    fn assistant(content: Vec<AssistantContent>) -> AgentMessage {
        AgentMessage::assistant(AssistantMessage {
            role: AssistantRole::Assistant,
            content,
            api: Api::from("unknown"),
            provider: ProviderId::from("p"),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: dpi_ai_core::Usage::zero(),
            stop_reason: dpi_ai_core::StopReason::Stop,
            deferred: None,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: JsNumber::new(0.0),
            duration_ms: None,
            extra: Extra::new(),
        })
    }

    fn text(text: &str) -> AssistantContent {
        AssistantContent::Text(TextContent {
            kind: dpi_ai_core::content::TextKind::Text,
            text: text.to_string(),
            text_signature: None,
            extra: Extra::new(),
        })
    }

    #[test]
    fn converts_user_assistant_and_tool_result_messages() {
        let tool_call = AssistantContent::ToolCall(ToolCall {
            kind: ToolCallKind::ToolCall,
            id: "call-1".to_string(),
            name: "read".to_string(),
            arguments: {
                let mut args = JsonObject::new();
                args.insert("path", JsonValue::from("a.txt"));
                args
            },
            thought_signature: None,
            namespace: None,
            arguments_error: None,
            extra: Extra::new(),
        });
        let messages = vec![
            AgentMessage::user_text("hi", JsNumber::new(0.0)),
            assistant(vec![text("hello"), tool_call]),
            AgentMessage::tool_result(ToolResultMessage {
                role: ToolResultRole::ToolResult,
                tool_call_id: "call-1".to_string(),
                tool_name: "read".to_string(),
                content: vec![UserContentBlock::Text(TextContent {
                    kind: dpi_ai_core::content::TextKind::Text,
                    text: "file".to_string(),
                    text_signature: None,
                    extra: Extra::new(),
                })],
                details: None,
                usage: None,
                nested_calls: None,
                is_error: false,
                timestamp: JsNumber::new(0.0),
                duration_ms: None,
                extra: Extra::new(),
            }),
        ];
        let events = to_transcript_events(&messages);
        assert_eq!(events.len(), 4);
        assert!(matches!(
            &events[0],
            TranscriptEvent::Message {
                role: TranscriptRole::User,
                ..
            }
        ));
        assert!(
            matches!(&events[1], TranscriptEvent::Message { role: TranscriptRole::Assistant, content: Some(JsonValue::String(s)), .. } if s == "hello")
        );
        match &events[2] {
            TranscriptEvent::ToolCall {
                id,
                name,
                arguments,
                ..
            } => {
                assert_eq!(id, "call-1");
                assert_eq!(name, "read");
                assert_eq!(
                    arguments.as_ref().unwrap().get("path").unwrap().as_str(),
                    Some("a.txt")
                );
            }
            other => panic!("{other:?}"),
        }
        match &events[3] {
            TranscriptEvent::ToolResult {
                tool_call_id,
                content,
                error,
                ..
            } => {
                assert_eq!(tool_call_id, "call-1");
                assert_eq!(content, &Some(JsonValue::String("file".to_string())));
                assert!(error.is_none());
            }
            other => panic!("{other:?}"),
        }
    }
}
