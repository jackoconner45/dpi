// Running one codemode script, ported from `extensions/codemode/execute.ts`.
//
// The script is JavaScript the model wrote, so the work is not the sandbox call (that is
// `dpi_codemode::Sandbox`) but everything around it: which tools the script may call and what a call
// resolves to, what the model is shown when the script succeeds or fails, and the output budget.
//
// The decisions this module carries, each of which a plausible port gets wrong:
//
//   * **What a nested call resolves to.** A tool that declares an `outputSchema` resolves to its
//     `structuredContent`, including for an *error* result that carried one (an MCP result with
//     `isError`), so a script can read the failure. Any other tool resolves to its text, and a failed
//     call rejects with that text. Only the script's own output reaches the model.
//   * **How output is laid out.** Providers join adjacent text blocks inconsistently, so more than one
//     text item gets a `==> text N/M <==` line, and `console.*` lines follow everything else in one
//     `<console_output>` block. Adjacent text items are then joined with a newline between them, and
//     the check reads the last non-empty *part* rather than the joined text, because reading the end of
//     a growing concatenation makes it quadratic.
//   * **Truncation keeps both ends.** A truncated output keeps its head and its tail, names the tokens
//     it removed, and spills the whole text to a temp file the model can `read` with an offset. Images
//     are appended after the kept text, so truncation drops no image.
//   * **Images are labelled before they are shown.** The model sees the image block but cannot read its
//     bytes, and scripts cannot write files, so a temp file per image is the model's only handle on it.
//     A failed write becomes part of the label rather than discarding a script whose calls already ran.
//   * **Calls still marked running are cancelled.** A script that ends, times out or is aborted leaves
//     its in-flight calls recorded, and reporting them as running would be a lie the row repeats.
//
// ## The `models` namespace
//
// `models.getModelsOfType`, `getAvailableOfType`, `getModelOfType`, `classify` and `generateImages` are
// here, spread into the script's `models` object in the original's order. Two of them (`classify`,
// `generateImages`) record a nested row and count their usage and generated images into the codemode
// result, and both go through the original's `MAX_CONCURRENT_MODEL_CALLS` limiter.
//
// Deviations, all of them forced by the port's registry surface rather than chosen:
//
//   * **No `AbortSignal` reaches the registry.** The original passes `{ signal }` into
//     `getAvailableOfType`/`classify`/`generateImages`; the port's `ModelRegistry` members take none.
//     Cancellation still reaches a call through the sandbox, which abandons the script and marks its
//     rows cancelled, but a registry call already in flight is not interrupted.
//   * **`classify`/`generateImages` run on a blocking thread.** They are registry host calls that drive
//     their own future with `Handle::block_on`, which panics inside an async context, and a sandbox tool
//     callback *is* an async context. [`RegistryModelCalls`] moves each call to
//     `tokio::task::spawn_blocking`, where the registry's bound transport handle is what it blocks on.
//   * **The registry is the host's.** The original reads `ctx.modelRegistry`; the port's
//     `ExtensionToolContext` has no model registry, so [`CodemodeToolOptions::model_runtime`] is where
//     the host supplies one, and without it the `models` namespace is not registered at all.
//   * **A described object prints its keys sorted,** and an explicit `null` argument reads as
//     `undefined`. `describe_value` takes a `JsonValue`, whose object map is a `BTreeMap`, and its
//     `null` arm is spelled `undefined`; the original prints insertion order and `null`. Only the
//     rendering of a *wrong* argument differs, which the message's hint covers either way.
//
// ## What is not ported, and why
//
//   * **The worker pool.** The original bounds concurrent sandboxes (`DPI_CODEMODE_MAX_WORKERS`, default
//     2) and queues scripts for a slot because each wasm VM shares the process's single thread.
//     `dpi-codemode` runs every execution on its own thread and owns no pool, so a script starts
//     immediately; `reserveCodemodeWorker`, its 60 s wait and its "no worker became free" message have
//     no counterpart, and `process.env.DPI_CODEMODE_MAX_WORKERS` is not read.
//   * **`sandbox.close()`** is not called: `dpi-codemode::Sandbox` owns each execution and releases it
//     when `execute` returns.
//   * **`performance.now()` is `dpi_ai::Clock`.** The library owns no clock, so the caller supplies one;
//     the header's wall time and each call's duration are monotonic readings.
//   * **`ctx.sessionManager.getBranch()` is a parameter.** The port's `ExtensionToolContext` carries no
//     session manager, so [`execute_codemode`] takes the branch the host has.
//   * **Schema values cross into `dpi-codemode` as `serde_json::Value`**, whose object map is sorted
//     here, so a declaration rendered for `describeTool()` lists an object's fields in sorted order
//     where the original lists them in schema order.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dpi_agent::{AgentMessage, AgentTool, AgentToolResult, CustomAgentMessage};
use dpi_ai::images::options::ImagesOptions;
use dpi_ai_core::content::{ImageContent, UserContentBlock};
use dpi_ai_core::{
    AnyModel, ClassifierContext, ImagesContext, JsonObject, JsonValue, ModelType, Usage,
};
use dpi_codemode::tool as codemode_tool;
use dpi_codemode::{
    ExecuteOptions, ExecutionResult, FnTool, Sandbox, ToolContext, ToolError, parse_source,
    to_identifier,
};

use crate::core::agent_session::seams::SessionEntry;
use crate::core::usage_totals::combine_usage;
use crate::extensions::AgentToolCallOutcome;
use crate::extensions::ExtensionToolContext;
use crate::extensions::codemode::tool::{
    CODEMODE_STORE_ENTRY_TYPE, CodemodeModelRuntime, CodemodeNestedCall, CodemodeNestedCallStatus,
    CodemodeStoreEntryData, CodemodeToolDetails, CodemodeToolInput, CodemodeToolOptions,
    get_codemode_callable_tools, to_codemode_declaration,
};
use crate::extensions::tool_definition::{ExecuteToolOptions, ToolNamespace};
use crate::extensions::tool_search::tool::{
    Bm25Ranker, DEFAULT_TOOL_SEARCH_LIMIT, ToolRanker, create_tool_search_document,
};
use crate::output_files::write_output_file;
use crate::truncate::{format_size, slice_head, slice_tail};

/// Characters of a nested call's arguments the row keeps.
const ARGS_PREVIEW_CHARS: usize = 200;

/// Characters of a nested call's error the row keeps.
const ERROR_PREVIEW_CHARS: usize = 500;

/// Heap limit for the QuickJS VM: a runaway script must not take the process down with it.
const CODEMODE_MEMORY_LIMIT_BYTES: usize = 256 * 1024 * 1024;

/// Default token budget for a script's output.
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 10_000;

/// Characters per token when estimating.
const CHARS_PER_TOKEN: u64 = 4;

/// The model types a script may name in a `models.*` call.
///
/// Read by [`to_model_type`], and by `run_model_call` when it looks for the type a wrongly-typed model
/// actually has.
pub const MODEL_TYPES: [ModelType; 3] = [ModelType::Chat, ModelType::Image, ModelType::Classifier];

/// The context shape a classify call must have, quoted in the error that refuses another.
const CLASSIFIER_CONTEXT_SHAPE: &str = "{ state: { ... }, images?: [{ type: \"image\", data: <base64>, mimeType }], questions: { <id>: { type: \"choice\", instructions, criteria: { <label>: <meaning> } } | { type: \"score\", instructions, criteria: [<lowest level>, ..., <highest level>] } | { type: \"bool\", instructions, criteria: { true: <meaning>, false: <meaning> } } } }";

/// `text.length > maxChars ? \`${sliceHead(text, maxChars - 3)}...\` : text`.
fn truncate_text(text: &str, max_chars: usize) -> String {
    if text.encode_utf16().count() > max_chars {
        format!("{}...", slice_head(text, max_chars.saturating_sub(3)))
    } else {
        text.to_owned()
    }
}

/// The row's argument preview: compact JSON of the call's arguments, cut to a fixed length.
fn preview_args(arguments: Option<&serde_json::Value>) -> String {
    match arguments {
        None => String::new(),
        Some(arguments) => truncate_text(&arguments.to_string(), ARGS_PREVIEW_CHARS),
    }
}

/// A result's text blocks, joined by a newline.
fn text_of(result: &AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            UserContentBlock::Text(text) => Some(text.text.clone()),
            UserContentBlock::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The model type a script named, or the message that lists the three it may name.
///
/// # Errors
///
/// The message for a name that is not one of the three, `undefined` included.
pub fn to_model_type(value: Option<&JsonValue>) -> Result<ModelType, String> {
    match value.and_then(JsonValue::as_str) {
        Some("chat") => Ok(ModelType::Chat),
        Some("image") => Ok(ModelType::Image),
        Some("classifier") => Ok(ModelType::Classifier),
        _ => Err(format!(
            "Unknown model type {}. Use \"chat\", \"image\", or \"classifier\".",
            value.map_or_else(|| "undefined".to_owned(), JsonValue::to_json_text)
        )),
    }
}

/// `provider` must be a string when it is given.
///
/// # Errors
///
/// `provider must be a string` for any other non-absent value.
pub fn to_provider(value: Option<&JsonValue>) -> Result<Option<String>, String> {
    match value {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err("provider must be a string".to_owned()),
    }
}

/// A catalog entry as a script sees it; `headers` is dropped because they can carry credentials.
#[must_use]
pub fn to_model_info(model: &AnyModel) -> JsonValue {
    let mut value = serde_json::to_value(model).unwrap_or(serde_json::Value::Null);
    if let serde_json::Value::Object(object) = &mut value {
        object.remove("headers");
    }
    JsonValue::from(value)
}

/// A script value in an error message: `a string`, `an array`, or its keys (`{ prompt }`).
fn describe_value(value: Option<&JsonValue>) -> String {
    match value {
        None | Some(JsonValue::Null) => "undefined".to_owned(),
        Some(JsonValue::Array(items)) => {
            if items.is_empty() {
                "an empty array".to_owned()
            } else {
                "an array".to_owned()
            }
        }
        Some(JsonValue::String(_)) => "a string".to_owned(),
        Some(JsonValue::Bool(_)) => "a boolean".to_owned(),
        Some(JsonValue::Number(_)) => "a number".to_owned(),
        Some(JsonValue::Object(object)) => {
            if object.is_empty() {
                return "{}".to_owned();
            }
            let keys: Vec<&str> = object.keys().take(6).collect();
            let suffix = if object.len() > 6 { ", ..." } else { "" };
            format!("{{ {}{suffix} }}", keys.join(", "))
        }
    }
}

/// Check a script's classifier context, so a mistake fails with the expected shape instead of a
/// provider error.
///
/// # Errors
///
/// The message that names the offending member and quotes the expected shape.
pub fn check_classifier_context(
    context: Option<&JsonValue>,
    docs_path: &str,
) -> Result<ClassifierContext, String> {
    let fail = |problem: String| {
        format!(
            "models.classify() {problem}. Expected context: {CLASSIFIER_CONTEXT_SHAPE}. See \"Classify\" in {docs_path}."
        )
    };
    let Some(JsonValue::Object(object)) = context else {
        return Err(fail(format!(
            "expects a context object as its second argument, got {}",
            describe_value(context)
        )));
    };
    let state = object.get("state");
    if !matches!(state, Some(JsonValue::Object(_))) {
        return Err(fail(format!(
            "context.state must be an object, got {}",
            describe_value(state)
        )));
    }
    if let Some(images) = object.get("images") {
        let JsonValue::Array(images) = images else {
            return Err(fail(format!(
                "context.images must be an array, got {}",
                describe_value(Some(images))
            )));
        };
        for (index, image) in images.iter().enumerate() {
            let block = image.as_object();
            let is_image = block
                .and_then(|block| block.get("type"))
                .and_then(JsonValue::as_str)
                == Some("image")
                && block
                    .and_then(|block| block.get("data"))
                    .and_then(JsonValue::as_str)
                    .is_some()
                && block
                    .and_then(|block| block.get("mimeType"))
                    .and_then(JsonValue::as_str)
                    .is_some();
            if !is_image {
                return Err(fail(format!(
                    "context.images[{index}] must be an image block, got {}",
                    describe_value(Some(image))
                )));
            }
        }
    }
    let questions = match object.get("questions") {
        Some(JsonValue::Object(questions)) if !questions.is_empty() => questions,
        other => {
            return Err(fail(format!(
                "context.questions must map question IDs to questions, got {}",
                describe_value(other)
            )));
        }
    };
    for (id, question) in questions.iter() {
        let at = format!("context.questions.{id}");
        let Some(question) = question.as_object() else {
            return Err(fail(format!(
                "{at} must be a question object, got {}",
                describe_value(Some(question))
            )));
        };
        if !matches!(question.get("instructions"), Some(JsonValue::String(_))) {
            return Err(fail(format!("{at}.instructions must be a string")));
        }
        let criteria = question.get("criteria");
        let strings = |values: Vec<&JsonValue>| {
            !values.is_empty()
                && values
                    .iter()
                    .all(|value| matches!(value, JsonValue::String(_)))
        };
        match question.get("type").and_then(JsonValue::as_str) {
            Some("choice") => {
                let ok = match criteria {
                    Some(JsonValue::Object(values)) => {
                        strings(values.iter().map(|(_, value)| value).collect())
                    }
                    _ => false,
                };
                if !ok {
                    return Err(fail(format!(
                        "{at} is a \"choice\" question, so criteria must map each label to its meaning"
                    )));
                }
            }
            Some("score") => {
                let ok = match criteria {
                    Some(JsonValue::Array(values)) => strings(values.iter().collect()),
                    _ => false,
                };
                if !ok {
                    return Err(fail(format!(
                        "{at} is a \"score\" question, so criteria must list the levels as strings, lowest first"
                    )));
                }
            }
            Some("bool") => {
                let ok = criteria
                    .and_then(JsonValue::as_object)
                    .is_some_and(|labels| {
                        matches!(labels.get("true"), Some(JsonValue::String(_)))
                            && matches!(labels.get("false"), Some(JsonValue::String(_)))
                    });
                if !ok {
                    return Err(fail(format!(
                        "{at} is a \"bool\" question, so criteria must be {{ true: string, false: string }}"
                    )));
                }
            }
            other => {
                return Err(fail(format!(
                    "{at}.type must be \"choice\", \"score\", or \"bool\", got {}",
                    other.map_or_else(
                        || "undefined".to_owned(),
                        |kind| JsonValue::String(kind.to_owned()).to_json_text()
                    )
                )));
            }
        }
    }
    // The shape is checked field by field above; the typed context is built from the same object.
    serde_json::from_value(serde_json::Value::from(JsonValue::Object(object.clone())))
        .map_err(|error| fail(format!("is not a classifier context ({error})")))
}

/// Check a script's image context, so a mistake such as `{ prompt }` fails with the expected shape.
///
/// # Errors
///
/// The message that names the offending block and states the expected shape.
pub fn check_images_context(
    context: Option<&JsonValue>,
    docs_path: &str,
) -> Result<ImagesContext, String> {
    let fail = |problem: String| {
        format!(
            "models.generateImages() {problem}. Expected context: {{ input: [{{ type: \"text\", text: <prompt> }}, ...optional {{ type: \"image\", data: <base64>, mimeType }} references] }}. See \"Generate images\" in {docs_path}."
        )
    };
    let Some(JsonValue::Object(object)) = context else {
        return Err(fail(format!(
            "expects a context object as its second argument, got {}",
            describe_value(context)
        )));
    };
    let input = match object.get("input") {
        Some(JsonValue::Array(input)) if !input.is_empty() => input,
        other => {
            return Err(fail(format!(
                "context.input must be a non-empty array of blocks, got {}",
                describe_value(other)
            )));
        }
    };
    for (index, block) in input.iter().enumerate() {
        let fields = block.as_object();
        let kind = fields
            .and_then(|fields| fields.get("type"))
            .and_then(JsonValue::as_str);
        let is_text = kind == Some("text")
            && fields
                .and_then(|fields| fields.get("text"))
                .and_then(JsonValue::as_str)
                .is_some();
        let is_image = kind == Some("image")
            && fields
                .and_then(|fields| fields.get("data"))
                .and_then(JsonValue::as_str)
                .is_some()
            && fields
                .and_then(|fields| fields.get("mimeType"))
                .and_then(JsonValue::as_str)
                .is_some();
        if !is_text && !is_image {
            return Err(fail(format!(
                "context.input[{index}] must be a text or image block, got {}",
                describe_value(Some(block))
            )));
        }
    }
    serde_json::from_value(serde_json::Value::from(JsonValue::Object(object.clone())))
        .map_err(|error| fail(format!("is not an image context ({error})")))
}

/// Validate optional generation options from a script; an unknown key throws, so a typo and a request
/// field such as `apiKey` never pass silently.
///
/// # Errors
///
/// The message that names the offending key or value.
pub fn check_images_options(
    options: Option<&JsonValue>,
    docs_path: &str,
) -> Result<Option<ImagesOptions>, String> {
    let Some(options) = options.filter(|options| !matches!(options, JsonValue::Null)) else {
        return Ok(None);
    };
    let fail = |problem: String| {
        format!(
            "models.generateImages() {problem}. Expected options: {{ aspectRatio?, size? }}. See \"Generate images\" in {docs_path}."
        )
    };
    let Some(object) = options.as_object() else {
        return Err(fail(format!(
            "expects an options object as its third argument, got {}",
            describe_value(Some(options))
        )));
    };
    if let Some(unknown) = object
        .keys()
        .find(|key| !matches!(*key, "aspectRatio" | "size"))
    {
        return Err(fail(format!("does not accept options.{unknown}")));
    }
    let mut checked = ImagesOptions::default();
    for (key, value) in [
        ("aspectRatio", object.get("aspectRatio")),
        ("size", object.get("size")),
    ] {
        let Some(value) = value else {
            continue;
        };
        let JsonValue::String(text) = value else {
            return Err(fail(format!(
                "options.{key} must be a non-empty string, got {}",
                describe_value(Some(value))
            )));
        };
        if text.trim().is_empty() {
            return Err(fail(format!(
                "options.{key} must be a non-empty string, got a string"
            )));
        }
        match key {
            "aspectRatio" => checked.aspect_ratio = Some(text.trim().to_owned()),
            _ => checked.size = Some(text.trim().to_owned()),
        }
    }
    Ok((checked.aspect_ratio.is_some() || checked.size.is_some()).then_some(checked))
}

/// `models.classify()` and `models.generateImages()` calls one script may have in flight; a
/// `Promise.all` over many items queues the rest.
const MAX_CONCURRENT_MODEL_CALLS: usize = 4;

/// How a `models.*` call ended, as its nested row reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelCallStop {
    /// The registry answered.
    Stop,
    /// The request failed.
    Error,
    /// The caller cancelled.
    Aborted,
}

/// What one `models.classify`/`models.generateImages` call produced: the value the script receives,
/// the fields its row reports, and the image blocks it returned.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelCallOutcome {
    /// The result a script reads, as the registry serialises it.
    pub result: serde_json::Value,
    /// How the call ended.
    pub stop_reason: ModelCallStop,
    /// The failure, when there is one.
    pub error_message: Option<String>,
    /// Usage the call reported, which the row's cost and the tool result's usage come from.
    pub usage: Option<Usage>,
    /// Image blocks the result carried, which the "the script did not show them" note counts.
    pub images: usize,
}

/// The model registry members `models.*` calls, behind a trait so a test can answer without a
/// provider and so the blocking registry calls have one place to be moved off the executor thread.
#[async_trait::async_trait]
pub trait CodemodeModelCalls: Send + Sync {
    /// `getModelsOfType`: every catalog entry of one type, optionally for one provider.
    fn models_of_type(&self, model_type: ModelType, provider: Option<&str>) -> Vec<AnyModel>;

    /// `getAvailableOfType`: the usable entries of one type.
    async fn available_of_type(
        &self,
        model_type: ModelType,
        provider: Option<&str>,
    ) -> Vec<AnyModel>;

    /// `getModelOfType`: one entry, or `None`.
    fn model_of_type(&self, model_type: ModelType, provider: &str, id: &str) -> Option<AnyModel>;

    /// `classify`.
    ///
    /// # Errors
    ///
    /// The registry's refusal: a model that is not a classifier model, or a call that cannot run.
    async fn classify(
        &self,
        model: &AnyModel,
        context: &ClassifierContext,
    ) -> Result<ModelCallOutcome, String>;

    /// `generateImages`.
    ///
    /// # Errors
    ///
    /// As [`Self::classify`].
    async fn generate_images(
        &self,
        model: &AnyModel,
        context: &ImagesContext,
        options: Option<&JsonValue>,
    ) -> Result<ModelCallOutcome, String>;
}

/// Runs a blocking registry call off the executor thread.
///
/// `ModelRegistry::classify`/`generate_images` drive their own future with `Handle::block_on`, which
/// panics inside an async context - and a sandbox tool callback is one. On a blocking thread the
/// registry blocks on the handle its session transport bound, which is why the host supplies a
/// registry built with `with_transport`.
async fn on_blocking_thread<T, F>(call: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(call).await {
        Ok(result) => result,
        Err(error) => Err(format!("the model call could not run: {error}")),
    }
}

/// `models.*` over the session's model registry.
pub struct RegistryModelCalls {
    registry: CodemodeModelRuntime,
}

impl RegistryModelCalls {
    /// The namespace over `registry`.
    #[must_use]
    pub fn new(registry: CodemodeModelRuntime) -> Self {
        Self { registry }
    }
}

impl std::fmt::Debug for RegistryModelCalls {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RegistryModelCalls").finish()
    }
}

#[async_trait::async_trait]
impl CodemodeModelCalls for RegistryModelCalls {
    fn models_of_type(&self, model_type: ModelType, provider: Option<&str>) -> Vec<AnyModel> {
        self.registry.get_models_of_type(model_type, provider)
    }

    async fn available_of_type(
        &self,
        model_type: ModelType,
        provider: Option<&str>,
    ) -> Vec<AnyModel> {
        self.registry
            .get_available_of_type(model_type, provider)
            .await
    }

    fn model_of_type(&self, model_type: ModelType, provider: &str, id: &str) -> Option<AnyModel> {
        self.registry.get_model_of_type(model_type, provider, id)
    }

    async fn classify(
        &self,
        model: &AnyModel,
        context: &ClassifierContext,
    ) -> Result<ModelCallOutcome, String> {
        let registry = Arc::clone(&self.registry);
        let model = model.clone();
        let context = context.clone();
        let result = on_blocking_thread(move || registry.classify(&model, &context, None)).await?;
        Ok(ModelCallOutcome {
            stop_reason: match result.stop_reason {
                dpi_ai_core::classifier::ClassifierStopReason::Stop => ModelCallStop::Stop,
                dpi_ai_core::classifier::ClassifierStopReason::Error => ModelCallStop::Error,
                dpi_ai_core::classifier::ClassifierStopReason::Aborted => ModelCallStop::Aborted,
            },
            error_message: result.error_message.clone(),
            usage: result.usage.clone(),
            images: 0,
            result: serde_json::to_value(&result).map_err(|error| {
                format!("models.classify() returned a result that could not be read: {error}")
            })?,
        })
    }

    async fn generate_images(
        &self,
        model: &AnyModel,
        context: &ImagesContext,
        options: Option<&JsonValue>,
    ) -> Result<ModelCallOutcome, String> {
        let registry = Arc::clone(&self.registry);
        let model = model.clone();
        let context = context.clone();
        let options = options.cloned();
        let result = on_blocking_thread(move || {
            registry.generate_images(&model, &context, options.as_ref())
        })
        .await?;
        Ok(ModelCallOutcome {
            stop_reason: match result.stop_reason {
                dpi_ai_core::image::ImagesStopReason::Stop => ModelCallStop::Stop,
                dpi_ai_core::image::ImagesStopReason::Error => ModelCallStop::Error,
                dpi_ai_core::image::ImagesStopReason::Aborted => ModelCallStop::Aborted,
            },
            error_message: result.error_message.clone(),
            usage: result.usage.clone(),
            images: result
                .output
                .iter()
                .filter(|block| matches!(block, dpi_ai_core::image::ImagesContent::Image(_)))
                .count(),
            result: serde_json::to_value(&result).map_err(|error| {
                format!("models.generateImages() returned a result that could not be read: {error}")
            })?,
        })
    }
}

/// How a model type is spelled in an error message.
fn model_type_name(model_type: ModelType) -> &'static str {
    match model_type {
        ModelType::Chat => "chat",
        ModelType::Image => "image",
        ModelType::Classifier => "classifier",
    }
}

/// `withArticle`: `an image`, `a classifier`.
fn with_article(word: &str) -> String {
    let article = match word.chars().next() {
        Some('a' | 'e' | 'i' | 'o' | 'u') => "an",
        _ => "a",
    };
    format!("{article} {word}")
}

/// A spread global's arguments, which cross the sandbox as one JSON array.
fn spread_args(args: Option<&serde_json::Value>) -> Vec<serde_json::Value> {
    args.and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// The generation hints a script gave, as the registry's options object.
fn images_options_json(options: Option<&ImagesOptions>) -> Option<JsonValue> {
    let options = options?;
    let mut object = JsonObject::default();
    if let Some(aspect_ratio) = options.aspect_ratio.as_ref() {
        object.insert("aspectRatio", JsonValue::String(aspect_ratio.clone()));
    }
    if let Some(size) = options.size.as_ref() {
        object.insert("size", JsonValue::String(size.clone()));
    }
    (!object.is_empty()).then_some(JsonValue::Object(object))
}

/// What the model calls of one script accumulate: usage, generated images, and the call numbering the
/// row ids use.
#[derive(Clone, Default)]
struct ModelAccount {
    usage: Arc<Mutex<Option<Usage>>>,
    generated_images: Arc<AtomicUsize>,
    call_count: Arc<AtomicUsize>,
}

impl ModelAccount {
    /// The number of the call being recorded, which is its position in the row's id.
    fn next_call(&self) -> usize {
        self.call_count.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Adds one call's usage to the script's total.
    fn add_usage(&self, usage: &Usage) {
        let mut total = self.usage.lock().unwrap_or_else(|error| error.into_inner());
        *total = Some(match total.as_ref() {
            Some(existing) => combine_usage(existing, usage),
            None => usage.clone(),
        });
    }

    /// Counts image blocks a `models.generateImages()` call returned.
    fn add_generated_images(&self, count: usize) {
        self.generated_images.fetch_add(count, Ordering::SeqCst);
    }

    /// The image blocks the script's calls returned.
    fn generated_images(&self) -> usize {
        self.generated_images.load(Ordering::SeqCst)
    }

    /// The script's combined usage, when any call reported one.
    fn usage(&self) -> Option<Usage> {
        self.usage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

/// The per-script state a `models.*` call records itself into.
#[derive(Clone)]
struct ModelScript {
    /// The codemode call the rows belong to.
    tool_call_id: String,
    /// The rows the script has recorded.
    log: CallLog,
    /// Tells the host the rows changed.
    publish: Arc<dyn Fn() + Send + Sync>,
    /// Usage and generated-image accounting for the codemode result.
    account: ModelAccount,
    /// Where a call's duration is read from.
    clock: dpi_ai::Clock,
    /// `MAX_CONCURRENT_MODEL_CALLS` slots for `classify`/`generateImages`.
    limiter: Arc<tokio::sync::Semaphore>,
}

/// The note a script that generated images without showing them is told about.
///
/// Read by [`execute_codemode`] after the script's own output is laid out; `None` when nothing was
/// generated or the script already showed an image.
#[must_use]
pub fn generated_images_note(generated: usize, shows_image: bool) -> Option<String> {
    if generated == 0 || shows_image {
        return None;
    }
    Some(format!(
        "Note: models.generateImages() returned {generated} image{} that the script did not show. Show each image block of result.output with image(block).",
        if generated == 1 { "" } else { "s" }
    ))
}

/// `runModelCall`: resolve the script's model by provider and id only, check the context, then run the
/// call as a nested row.
///
/// A script-supplied `baseUrl` or `headers` must never receive the credentials, which is why only the
/// two identifying fields are read and the registry's own copy is what the call uses.
async fn run_model_call<T, F, Fut>(
    name: &str,
    model_type: ModelType,
    args: &[serde_json::Value],
    models: &dyn CodemodeModelCalls,
    script: &ModelScript,
    check_context: impl FnOnce(Option<&serde_json::Value>) -> Result<T, String>,
    run: F,
) -> Result<serde_json::Value, ToolError>
where
    F: FnOnce(AnyModel, T) -> Fut,
    Fut: std::future::Future<Output = Result<ModelCallOutcome, String>>,
{
    let type_name = model_type_name(model_type);
    let list_hint = format!(
        "List the {type_name} models you can use with models.getAvailableOfType(\"{type_name}\")."
    );
    let given = args.first().map(|value| JsonValue::from(value.clone()));
    let provider = given
        .as_ref()
        .and_then(JsonValue::as_object)
        .and_then(|object| object.get("provider"))
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let id = given
        .as_ref()
        .and_then(JsonValue::as_object)
        .and_then(|object| object.get("id"))
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let (Some(provider), Some(id)) = (provider, id) else {
        // `undefined` arrives as a missing argument: spread arguments cross the sandbox as a JSON array.
        let undefined_hint = if matches!(args.first(), None | Some(serde_json::Value::Null)) {
            " models.getModelOfType() returns undefined for an unknown provider or id."
        } else {
            ""
        };
        return Err(ToolError::new(format!(
            "{name}() expects {} model as its first argument, got {}.{undefined_hint} {list_hint}",
            with_article(type_name),
            describe_value(given.as_ref())
        )));
    };
    let reference = format!("{provider}/{id}");
    let Some(resolved) = models.model_of_type(model_type, &provider, &id) else {
        let actual = MODEL_TYPES.iter().copied().find(|other| {
            *other != model_type && models.model_of_type(*other, &provider, &id).is_some()
        });
        return Err(ToolError::new(match actual {
            Some(actual) => format!(
                "\"{reference}\" is {} model, not {} model. {list_hint}",
                with_article(model_type_name(actual)),
                with_article(type_name)
            ),
            None => format!("Unknown {type_name} model \"{reference}\". {list_hint}"),
        }));
    };
    let checked = check_context(args.get(1)).map_err(ToolError::new)?;

    // The row names the registry's own entry, not the script's claim about it.
    let resolved_reference = format!("{}/{}", resolved.provider().as_str(), resolved.id());
    let position = script.log.start(CodemodeNestedCall {
        id: format!(
            "{}/{name}/{}",
            script.tool_call_id,
            script.account.next_call()
        ),
        name: name.to_owned(),
        args: resolved_reference,
        status: CodemodeNestedCallStatus::Running,
        ..CodemodeNestedCall::default()
    });
    (script.publish)();
    let started = script.clock.monotonic_ms();
    let permit = script
        .limiter
        .acquire()
        .await
        .map_err(|_| ToolError::new(format!("{name}() could not start")))?;
    let outcome = run(resolved, checked).await;
    drop(permit);
    let elapsed = script.clock.monotonic_ms() - started;
    let outcome = outcome.map_err(ToolError::new)?;
    let stop = outcome.stop_reason;
    let error_message = outcome.error_message.clone();
    let usage = outcome.usage.clone();
    script.log.update(position, |call| {
        call.duration_ms = Some(elapsed);
        call.status = match stop {
            ModelCallStop::Stop => CodemodeNestedCallStatus::Ok,
            ModelCallStop::Error => CodemodeNestedCallStatus::Error,
            ModelCallStop::Aborted => CodemodeNestedCallStatus::Cancelled,
        };
        if let Some(error) = error_message.as_ref() {
            call.error = Some(truncate_text(error, ERROR_PREVIEW_CHARS));
        }
        if let Some(usage) = usage.as_ref() {
            call.cost = Some(usage.cost.total.get());
            script.account.add_usage(usage);
        }
    });
    if outcome.images > 0 {
        script.account.add_generated_images(outcome.images);
    }
    (script.publish)();
    Ok(outcome.result)
}

/// `createModelGlobals`: `models.*` for scripts.
///
/// Classifier and image calls appear as nested rows so the renderer shows them, and their usage goes
/// into the result. Rows show only the model, never prompts or image data.
fn create_model_globals(
    models: Arc<dyn CodemodeModelCalls>,
    script: ModelScript,
    docs_path: String,
) -> Vec<FnTool> {
    let get_models_of_type = {
        let models = Arc::clone(&models);
        codemode_tool("models.getModelsOfType", move |args, _context| {
            let models = Arc::clone(&models);
            async move {
                let args = spread_args(args.as_ref());
                let type_value = args.first().map(|value| JsonValue::from(value.clone()));
                let model_type = to_model_type(type_value.as_ref()).map_err(ToolError::new)?;
                let provider_value = args.get(1).map(|value| JsonValue::from(value.clone()));
                let provider = to_provider(provider_value.as_ref()).map_err(ToolError::new)?;
                let infos = models.models_of_type(model_type, provider.as_deref());
                Ok(Some(serde_json::Value::from(JsonValue::Array(
                    infos.iter().map(to_model_info).collect(),
                ))))
            }
        })
        .spread()
    };

    let get_available_of_type = {
        let models = Arc::clone(&models);
        codemode_tool("models.getAvailableOfType", move |args, _context| {
            let models = Arc::clone(&models);
            async move {
                let args = spread_args(args.as_ref());
                let type_value = args.first().map(|value| JsonValue::from(value.clone()));
                let model_type = to_model_type(type_value.as_ref()).map_err(ToolError::new)?;
                let provider_value = args.get(1).map(|value| JsonValue::from(value.clone()));
                let provider = to_provider(provider_value.as_ref()).map_err(ToolError::new)?;
                let infos = models
                    .available_of_type(model_type, provider.as_deref())
                    .await;
                Ok(Some(serde_json::Value::from(JsonValue::Array(
                    infos.iter().map(to_model_info).collect(),
                ))))
            }
        })
        .spread()
    };

    let get_model_of_type = {
        let models = Arc::clone(&models);
        codemode_tool("models.getModelOfType", move |args, _context| {
            let models = Arc::clone(&models);
            async move {
                let args = spread_args(args.as_ref());
                let provider = args.get(1).and_then(serde_json::Value::as_str);
                let id = args.get(2).and_then(serde_json::Value::as_str);
                let (Some(provider), Some(id)) = (provider, id) else {
                    let described: Vec<String> = args
                        .iter()
                        .map(|value| describe_value(Some(&JsonValue::from(value.clone()))))
                        .collect();
                    return Err(ToolError::new(format!(
                        "models.getModelOfType(type, provider, id) expects three strings, got ({}). The provider and the id are separate arguments, for example models.getModelOfType(\"classifier\", \"typesafe\", \"jev-latest\").",
                        described.join(", ")
                    )));
                };
                let type_value = args.first().map(|value| JsonValue::from(value.clone()));
                let model_type = to_model_type(type_value.as_ref()).map_err(ToolError::new)?;
                Ok(models
                    .model_of_type(model_type, provider, id)
                    .map(|model| serde_json::Value::from(to_model_info(&model))))
            }
        })
        .spread()
    };

    let classify = {
        let models = Arc::clone(&models);
        let script = script.clone();
        let docs_path = docs_path.clone();
        codemode_tool("models.classify", move |args, _context| {
            let models = Arc::clone(&models);
            let script = script.clone();
            let docs_path = docs_path.clone();
            async move {
                let args = spread_args(args.as_ref());
                let calls = Arc::clone(&models);
                run_model_call(
                    "models.classify",
                    ModelType::Classifier,
                    &args,
                    models.as_ref(),
                    &script,
                    |context| {
                        let context = context.map(|value| JsonValue::from(value.clone()));
                        check_classifier_context(context.as_ref(), &docs_path)
                    },
                    move |resolved, context| async move { calls.classify(&resolved, &context).await },
                )
                .await
                .map(Some)
            }
        })
        .spread()
    };

    let generate_images = {
        let models = Arc::clone(&models);
        let script = script.clone();
        let docs_path = docs_path.clone();
        codemode_tool("models.generateImages", move |args, _context| {
            let models = Arc::clone(&models);
            let script = script.clone();
            let docs_path = docs_path.clone();
            async move {
                let args = spread_args(args.as_ref());
                let calls = Arc::clone(&models);
                run_model_call(
                    "models.generateImages",
                    ModelType::Image,
                    &args,
                    models.as_ref(),
                    &script,
                    |context| {
                        let context = context.map(|value| JsonValue::from(value.clone()));
                        let checked = check_images_context(context.as_ref(), &docs_path)?;
                        let options_value =
                            args.get(2).map(|value| JsonValue::from(value.clone()));
                        let options = check_images_options(options_value.as_ref(), &docs_path)?;
                        Ok((checked, options))
                    },
                    move |resolved, (context, options): (ImagesContext, Option<ImagesOptions>)| async move {
                        calls
                            .generate_images(
                                &resolved,
                                &context,
                                images_options_json(options.as_ref()).as_ref(),
                            )
                            .await
                    },
                )
                .await
                .map(Some)
            }
        })
        .spread()
    };

    vec![
        get_models_of_type,
        get_available_of_type,
        get_model_of_type,
        classify,
        generate_images,
    ]
}

/// Whether a session entry's payload is a `codemode-store` write.
fn store_entry_data(data: Option<&JsonValue>) -> Option<CodemodeStoreEntryData> {
    let object = data?.as_object()?;
    let set = object.get("set")?.as_object()?.clone();
    let delete = object
        .get("delete")?
        .as_array()?
        .iter()
        .map(|key| key.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    Some(CodemodeStoreEntryData { set, delete })
}

/// The values `load()` sees: the `codemode-store` entries on the branch, applied from the root.
///
/// The original filters `branch` for `type: "custom"` entries with `customType: "codemode-store"`. The
/// port's branch view keeps an injected entry as a custom *message* whose members are preserved verbatim,
/// so that is where the write is read from.
#[must_use]
pub fn read_codemode_store(branch: &[SessionEntry]) -> JsonObject {
    let mut store: BTreeMap<String, JsonValue> = BTreeMap::new();
    for entry in branch {
        let SessionEntry::Message { message, .. } = entry else {
            continue;
        };
        let AgentMessage::Custom(CustomAgentMessage { data, .. }) = message else {
            continue;
        };
        let Some(object) = data.as_object() else {
            continue;
        };
        if object.get("customType").and_then(JsonValue::as_str) != Some(CODEMODE_STORE_ENTRY_TYPE) {
            continue;
        }
        let Some(write) = store_entry_data(object.get("data")) else {
            continue;
        };
        for key in &write.delete {
            store.remove(key);
        }
        for (key, value) in write.set.iter() {
            store.insert((*key).to_owned(), value.clone());
        }
    }
    let mut out = JsonObject::default();
    for (key, value) in store {
        out.insert(key, value);
    }
    out
}

/// Like the script's `text()`: strings as they are, other values as compact JSON.
fn value_text(value: &JsonValue) -> String {
    match value {
        JsonValue::String(text) => text.clone(),
        other => other.to_json_text(),
    }
}

/// Lays the script's output out so the model can tell items apart.
fn format_output(output: &[dpi_codemode::OutputItem]) -> Vec<dpi_codemode::OutputItem> {
    let total = output
        .iter()
        .filter(|item| matches!(item, dpi_codemode::OutputItem::Text { console: false, .. }))
        .count();
    let mut items = Vec::new();
    let mut console_lines: Vec<String> = Vec::new();
    let mut index = 0;
    for item in output {
        match item {
            dpi_codemode::OutputItem::Image { .. } => items.push(item.clone()),
            dpi_codemode::OutputItem::Text {
                text,
                console: true,
            } => console_lines.push(text.clone()),
            dpi_codemode::OutputItem::Text {
                text,
                console: false,
            } => {
                index += 1;
                let rendered = if total > 1 {
                    format!("==> text {index}/{total} <==\n{text}")
                } else {
                    text.clone()
                };
                items.push(dpi_codemode::OutputItem::text(rendered));
            }
        }
    }
    if !console_lines.is_empty() {
        items.push(dpi_codemode::OutputItem::text(format!(
            "<console_output>\n{}\n</console_output>",
            console_lines.join("\n")
        )));
    }
    items
}

/// Joins adjacent text items into one, each part starting on its own line.
///
/// The separator check reads the last non-empty part rather than the joined text: reading the end of a
/// growing concatenation makes the original's check quadratic. `console` items are text items here; the
/// marker only decides the layout in [`format_output`], which runs before this.
fn join_adjacent_text(items: &[dpi_codemode::OutputItem]) -> Vec<dpi_codemode::OutputItem> {
    let mut joined = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    let mut last_part = String::new();
    for item in items {
        let dpi_codemode::OutputItem::Text { text, .. } = item else {
            if !parts.is_empty() {
                joined.push(dpi_codemode::OutputItem::text(parts.join("")));
            }
            parts.clear();
            last_part.clear();
            joined.push(item.clone());
            continue;
        };
        if !last_part.is_empty() && !last_part.ends_with('\n') {
            parts.push("\n".to_owned());
            last_part = "\n".to_owned();
        }
        parts.push(text.clone());
        if !text.is_empty() {
            last_part = text.clone();
        }
    }
    if !parts.is_empty() {
        joined.push(dpi_codemode::OutputItem::text(parts.join("")));
    }
    joined
}

/// The line a failed script shows for the calls it made before it failed.
fn format_call_summary(calls: &[CodemodeNestedCall]) -> String {
    if calls.is_empty() {
        return "No tool calls were made.".to_owned();
    }
    format!(
        "Tool calls made before the failure (they are not undone): {}",
        calls
            .iter()
            .map(|call| format!("{} ({})", call.name, call.status.as_str()))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// The failure text: the script's own stack, or the sandbox's reason, then what the script did first.
fn format_error(result: &ExecutionResult, calls: &[CodemodeNestedCall]) -> String {
    let Some(error) = result.error() else {
        return format_call_summary(calls);
    };
    let head = match error.kind {
        dpi_codemode::ErrorKind::Script => error.stack.clone().unwrap_or_else(|| {
            format!(
                "{}: {}",
                error.name.clone().unwrap_or_else(|| "Error".to_owned()),
                error.message
            )
        }),
        dpi_codemode::ErrorKind::Timeout => format!("Script timed out: {}", error.message),
        dpi_codemode::ErrorKind::Aborted => format!("Script aborted: {}", error.message),
        dpi_codemode::ErrorKind::Sandbox => format!("Script sandbox failed: {}", error.message),
    };
    format!("{head}\n\n{}", format_call_summary(calls))
}

/// The outcome of spilling the full output to a temp file.
enum Spilled {
    Path(String),
    Failed(String),
}

/// Writes the full text output to a temp file, like bash does for truncated output.
fn spill_output(text: &str) -> Spilled {
    match write_output_file("dpi-codemode", ".txt", text.as_bytes()) {
        Ok(path) => Spilled::Path(path.display().to_string()),
        Err(error) => Spilled::Failed(error.to_string()),
    }
}

/// The file extension of an image type `image()` accepts.
fn image_extension(mime_type: &str) -> Option<&'static str> {
    match mime_type {
        "image/png" => Some(".png"),
        "image/jpeg" => Some(".jpg"),
        "image/gif" => Some(".gif"),
        "image/webp" => Some(".webp"),
        _ => None,
    }
}

/// The label before one image: its path and size, or why it could not be written.
fn image_label(data: &str, mime_type: &str) -> String {
    use base64::Engine as _;
    let bytes = match base64::engine::general_purpose::STANDARD.decode(data) {
        Ok(bytes) => bytes,
        Err(error) => return format!("[Image ({mime_type}) could not be decoded: {error}]"),
    };
    let kind = format!("{mime_type}, {}", format_size(bytes.len()));
    let Some(extension) = image_extension(mime_type) else {
        return format!(
            "[Image ({kind}) could not be saved: No file extension for image type {mime_type}]"
        );
    };
    match write_output_file("dpi-codemode", extension, &bytes) {
        Ok(path) => format!("[Image saved to {} ({kind})]", path.display()),
        Err(error) => format!("[Image ({kind}) could not be saved: {error}]"),
    }
}

/// Saves each image to a temp file and puts a text item with its path before it.
///
/// Images shown more than once are saved once. A failed write becomes part of the label, because the
/// script's tool calls already ran and discarding their result would lose them.
fn save_images(items: Vec<dpi_codemode::OutputItem>) -> Vec<dpi_codemode::OutputItem> {
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match &item {
            dpi_codemode::OutputItem::Image { data, mime_type } => {
                let label = match labels.get(data) {
                    Some(label) => label.clone(),
                    None => {
                        let label = image_label(data, mime_type);
                        labels.insert(data.clone(), label.clone());
                        label
                    }
                };
                out.push(dpi_codemode::OutputItem::text(label));
                out.push(item);
            }
            dpi_codemode::OutputItem::Text { .. } => out.push(item),
        }
    }
    out
}

/// The result of applying the output budget.
struct TruncatedOutput {
    items: Vec<dpi_codemode::OutputItem>,
    full_output_path: Option<String>,
}

/// Applies the token budget: past it, the text items become one item keeping the start and end of the
/// text, images follow it, and the whole text is written to a temp file.
fn truncate_output(items: Vec<dpi_codemode::OutputItem>, max_tokens: u64) -> TruncatedOutput {
    let texts: Vec<String> = items
        .iter()
        .filter_map(|item| match item {
            dpi_codemode::OutputItem::Text { text, .. } => Some(text.clone()),
            dpi_codemode::OutputItem::Image { .. } => None,
        })
        .collect();
    let combined = texts.join("\n");
    let combined_units = combined.encode_utf16().count() as u64;
    let budget = max_tokens * CHARS_PER_TOKEN;
    if texts.is_empty() || combined_units <= budget {
        return TruncatedOutput {
            items,
            full_output_path: None,
        };
    }
    let head_chars = usize::try_from(budget / 2).unwrap_or(usize::MAX);
    let tail_chars = usize::try_from(budget - budget / 2).unwrap_or(usize::MAX);
    let removed = combined_units.saturating_sub(head_chars as u64 + tail_chars as u64);
    let head = slice_head(&combined, head_chars);
    let tail = slice_tail(&combined, tail_chars);
    let mut text = format!(
        "Warning: truncated output (original token count: {})\nTotal output lines: {}\n\n{head}…{} tokens truncated…{tail}",
        combined_units.div_ceil(CHARS_PER_TOKEN),
        combined.split('\n').count(),
        removed.div_ceil(CHARS_PER_TOKEN)
    );
    let full_output_path = match spill_output(&combined) {
        Spilled::Path(path) => {
            text.push_str(&format!(
                "\n\n[Full output: {path} (read with offset/limit)]"
            ));
            Some(path)
        }
        Spilled::Failed(error) => {
            text.push_str(&format!("\n\n[Could not save the full output: {error}]"));
            None
        }
    };
    let mut out = vec![dpi_codemode::OutputItem::text(text)];
    out.extend(
        items
            .into_iter()
            .filter(|item| matches!(item, dpi_codemode::OutputItem::Image { .. })),
    );
    TruncatedOutput {
        items: out,
        full_output_path,
    }
}

/// The value a script receives for a nested call.
fn to_script_value(
    tool: &dyn AgentTool,
    outcome: &AgentToolCallOutcome,
) -> Result<Option<serde_json::Value>, ToolError> {
    let is_error = outcome.result.is_error == Some(true);
    if tool.output_schema().is_some() {
        if let Some(structured) = outcome.result.structured_content.as_ref() {
            return Ok(Some(serde_json::Value::from(structured.clone())));
        }
    }
    let text = text_of(&outcome.result);
    if is_error {
        return Err(ToolError::new(if text.is_empty() {
            format!("Tool \"{}\" failed", tool.name())
        } else {
            text
        }));
    }
    Ok(Some(serde_json::Value::String(text)))
}

/// The content blocks a script's output becomes.
fn to_content(items: &[dpi_codemode::OutputItem]) -> Vec<UserContentBlock> {
    items
        .iter()
        .map(|item| match item {
            dpi_codemode::OutputItem::Text { text, .. } => {
                UserContentBlock::Text(dpi_ai_core::TextContent::new(text))
            }
            dpi_codemode::OutputItem::Image { data, mime_type } => {
                UserContentBlock::Image(ImageContent {
                    kind: dpi_ai_core::content::ImageKind::Image,
                    data: data.clone(),
                    mime_type: mime_type.clone(),
                    extra: dpi_ai_core::Extra::new(),
                })
            }
        })
        .collect()
}

/// The nested calls a script made, shared with the tool closures that record them.
#[derive(Clone, Default)]
struct CallLog {
    calls: Arc<Mutex<Vec<CodemodeNestedCall>>>,
}

impl CallLog {
    /// Records a call, answering its position so the row can be found again when it finishes.
    fn start(&self, call: CodemodeNestedCall) -> usize {
        let mut calls = self.calls.lock().unwrap_or_else(|error| error.into_inner());
        calls.push(call);
        calls.len() - 1
    }

    /// Updates one recorded call by position.
    fn update(&self, position: usize, change: impl FnOnce(&mut CodemodeNestedCall)) {
        let mut calls = self.calls.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(call) = calls.get_mut(position) {
            change(call);
        }
    }

    /// The calls as the details record them.
    fn snapshot(&self) -> Vec<CodemodeNestedCall> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Marks every call still running as cancelled, which a script that ended early leaves behind.
    fn cancel_running(&self) {
        for call in self
            .calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter_mut()
        {
            if call.status == CodemodeNestedCallStatus::Running {
                call.status = CodemodeNestedCallStatus::Cancelled;
            }
        }
    }
}

/// The details a partial update reports: the calls so far, and no output path yet.
fn snapshot_details(log: &CallLog) -> CodemodeToolDetails {
    CodemodeToolDetails {
        calls: log.snapshot(),
        full_output_path: None,
    }
}

/// The result a script that could not start reports.
fn failed_start(header: &str, error: &str, log: &CallLog) -> AgentToolResult {
    AgentToolResult {
        content: vec![
            UserContentBlock::Text(dpi_ai_core::TextContent::new(header)),
            UserContentBlock::Text(dpi_ai_core::TextContent::new(format!(
                "Script error:\n{error}"
            ))),
        ],
        details: Some(snapshot_details(log).to_json()),
        is_error: Some(true),
        ..AgentToolResult::default()
    }
}

/// Runs one script.
///
/// Without a session context (a plain `Agent` or a direct call) scripts cannot call tools, `store()`
/// starts empty, and writes are dropped.
pub async fn execute_codemode(
    tool_call_id: &str,
    input: &CodemodeToolInput,
    signal: Option<dpi_ai_core::CancelToken>,
    on_update: Option<Arc<dyn Fn(AgentToolResult) + Send + Sync>>,
    ctx: Option<Arc<dyn ExtensionToolContext>>,
    options: &CodemodeToolOptions,
) -> AgentToolResult {
    let clock = options.clock.clone();
    let branch: Vec<SessionEntry> = options
        .branch
        .as_ref()
        .map(|branch| branch())
        .unwrap_or_default();
    let started_at = clock.monotonic_ms();
    let log = CallLog::default();
    // `parseCodemodeSource` throws on an empty script or a misplaced options line, and a thrown input is
    // the tool's failure result rather than a panic.
    let parsed = match parse_source(&input.code) {
        Ok(parsed) => parsed,
        Err(error) => {
            let header = "Script failed\nWall time 0.0 seconds\nOutput:\n".to_owned();
            return failed_start(
                &header,
                &format!("Script error:\n{}", error.message()),
                &log,
            );
        }
    };
    let publish = {
        let on_update = on_update.clone();
        let log = log.clone();
        move || {
            if let Some(on_update) = on_update.as_ref() {
                on_update(AgentToolResult {
                    content: Vec::new(),
                    details: Some(snapshot_details(&log).to_json()),
                    ..AgentToolResult::default()
                });
            }
        }
    };
    let publish: Arc<dyn Fn() + Send + Sync> = Arc::new(publish);
    // Show the script as running before its first nested call, so the row's timer starts.
    publish();

    let callable = ctx
        .as_ref()
        .map(|ctx| get_codemode_callable_tools(&ctx.tools()))
        .unwrap_or_default();
    let guidelines = options
        .get_tool_guidelines
        .as_ref()
        .map(|guidelines| guidelines());
    let samples: BTreeMap<String, String> = callable
        .iter()
        .map(|tool| {
            let tool_guidelines = guidelines
                .as_ref()
                .and_then(|guidelines| guidelines.get(tool.name()))
                .cloned()
                .unwrap_or_default();
            (
                tool.name().to_owned(),
                to_codemode_declaration(tool.as_ref(), &tool_guidelines).render_sample(),
            )
        })
        .collect();

    let mut sandbox = Sandbox::new().with_memory_limit(CODEMODE_MEMORY_LIMIT_BYTES);
    if let Some(timeout) = parsed.options.timeout_ms {
        sandbox = sandbox.with_timeout_ms(timeout);
    }
    let model_script = ModelScript {
        tool_call_id: tool_call_id.to_owned(),
        log: log.clone(),
        publish: Arc::clone(&publish),
        account: ModelAccount::default(),
        clock: clock.clone(),
        limiter: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_MODEL_CALLS)),
    };
    let mut sandbox_problem: Option<String> = None;
    for tool in &callable {
        let name = tool.name().to_owned();
        let registered = nested_tool(
            Arc::clone(tool),
            samples.get(&name).cloned().unwrap_or_default(),
            tool_call_id.to_owned(),
            log.clone(),
            Arc::clone(&publish),
            ctx.clone(),
            clock.clone(),
        );
        if let Err(problem) = sandbox.register_tool(registered) {
            sandbox_problem = Some(problem);
            break;
        }
    }
    if sandbox_problem.is_none() {
        for global in create_discovery_globals(&callable, &samples, options) {
            if let Err(problem) = sandbox.register_global(global) {
                sandbox_problem = Some(problem);
                break;
            }
        }
    }
    if sandbox_problem.is_none() {
        // The original registers these only when the setting is on and the context carries a registry;
        // a host with neither gets no `models` namespace rather than one that only fails.
        if let Some(registry) = options.model_runtime.clone().filter(|_| options.models) {
            let docs_path = options.docs_path.clone().unwrap_or_else(|| {
                crate::extensions::codemode::tool::codemode_docs_path(
                    &crate::config::get_package_dir(""),
                )
            });
            let calls: Arc<dyn CodemodeModelCalls> = Arc::new(RegistryModelCalls::new(registry));
            for global in create_model_globals(calls, model_script.clone(), docs_path) {
                if let Err(problem) = sandbox.register_global(global) {
                    sandbox_problem = Some(problem);
                    break;
                }
            }
        }
    }
    if let Some(problem) = sandbox_problem {
        let wall_time = (clock.monotonic_ms() - started_at) / 1000.0;
        let header = format!("Script failed\nWall time {wall_time:.1} seconds\nOutput:\n");
        return failed_start(
            &header,
            &format!(
                "Script error:\nScript sandbox failed: {problem}\n\nThe script did not start."
            ),
            &log,
        );
    }

    let store = read_codemode_store(&branch);
    let (sandbox_signal, signal_watch) = bridge_signal(signal.as_ref());
    let execute_options = ExecuteOptions {
        signal: sandbox_signal,
        timeout_ms: parsed.options.timeout_ms,
        store: store
            .iter()
            .map(|(key, value)| (key.to_owned(), serde_json::Value::from(value.clone())))
            .collect(),
    };
    let executed = sandbox.execute(parsed.code.clone(), execute_options).await;
    if let Some(watch) = signal_watch {
        watch.abort();
    }
    let result = match executed {
        Ok(result) => result,
        Err(problem) => {
            let wall_time = (clock.monotonic_ms() - started_at) / 1000.0;
            let header = format!("Script failed\nWall time {wall_time:.1} seconds\nOutput:\n");
            return failed_start(
                &header,
                &format!(
                    "Script error:\nScript sandbox failed: {problem}\n\nThe script did not start."
                ),
                &log,
            );
        }
    };
    // Calls still marked running were cut off by the script ending, a timeout, or an abort.
    log.cancel_running();

    let mut script_output: Vec<dpi_codemode::OutputItem> = result.output().to_vec();
    if let Some(writes) = result.store_writes() {
        let set: JsonObject = writes
            .set
            .iter()
            .map(|(key, value)| (key.clone(), JsonValue::from(value.clone())))
            .collect();
        if !set.is_empty() || !writes.delete.is_empty() {
            if let Some(append_entry) = options.append_entry.as_ref() {
                append_entry(
                    CODEMODE_STORE_ENTRY_TYPE,
                    CodemodeStoreEntryData {
                        set,
                        delete: writes.delete.clone(),
                    },
                );
            }
        }
    }
    if let Some(value) = result.value() {
        // A returned value is appended like `text()`.
        script_output.push(dpi_codemode::OutputItem::text(value_text(
            &JsonValue::from(value.clone()),
        )));
    }
    let mut items = format_output(&script_output);
    if !result.is_ok() {
        items.push(dpi_codemode::OutputItem::text(format!(
            "Script error:\n{}",
            format_error(&result, &log.snapshot())
        )));
    }
    // A script that generated images without showing any is told so, because the output is the only
    // place the images could have reached the model.
    if let Some(note) = generated_images_note(
        model_script.account.generated_images(),
        items
            .iter()
            .any(|item| matches!(item, dpi_codemode::OutputItem::Image { .. })),
    ) {
        items.push(dpi_codemode::OutputItem::text(note));
    }
    let truncated = truncate_output(
        join_adjacent_text(&items),
        parsed
            .options
            .max_output_tokens
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS),
    );
    // After truncation, which joins the text items and moves images after them, so each path stays next
    // to its image and is never cut.
    let output = save_images(truncated.items);
    let wall_time = (clock.monotonic_ms() - started_at) / 1000.0;
    let header = format!(
        "{}\nWall time {wall_time:.1} seconds\nOutput:\n",
        if result.is_ok() {
            "Script completed"
        } else {
            "Script failed"
        }
    );
    let mut content = vec![UserContentBlock::Text(dpi_ai_core::TextContent::new(
        header,
    ))];
    content.extend(to_content(&output));
    AgentToolResult {
        content,
        details: Some(
            CodemodeToolDetails {
                calls: log.snapshot(),
                full_output_path: truncated.full_output_path,
            }
            .to_json(),
        ),
        // The model calls a script made report their usage with the script's own result, as the
        // original's `usage` field does.
        usage: model_script.account.usage(),
        is_error: (!result.is_ok()).then_some(true),
        ..AgentToolResult::default()
    }
}

/// How often the bridge checks the caller's flag.
///
/// `dpi_ai_core::CancelToken` is a bare flag with no callback registry (its own docs say so) and
/// `dpi_codemode` has its own token type, so forwarding an abort across the crate boundary is a poll. The
/// sandbox itself polls its flag on the same order of frequency, so this adds no latency a script can
/// observe.
const CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// Forwards a caller's cancellation into a sandbox token, and the task that does it.
///
/// The original hands one `AbortSignal` to the sandbox and to every nested call. The handle must be
/// aborted once the script returns, or the poll would outlive it.
fn bridge_signal(
    signal: Option<&dpi_ai_core::CancelToken>,
) -> (
    Option<dpi_codemode::CancelToken>,
    Option<tokio::task::JoinHandle<()>>,
) {
    let Some(signal) = signal else {
        return (None, None);
    };
    let canceller = dpi_codemode::Canceller::new();
    let token = canceller.token();
    if signal.is_cancelled() {
        canceller.cancel("aborted");
        return (Some(token), None);
    }
    let watched = signal.clone();
    let handle = tokio::spawn(async move {
        loop {
            if watched.is_cancelled() {
                canceller.cancel("aborted");
                return;
            }
            tokio::time::sleep(CANCEL_POLL).await;
        }
    });
    (Some(token), Some(handle))
}

/// One callable tool, as the sandbox sees it: a nested call that records itself and hands back the
/// value the script receives.
fn nested_tool(
    tool: Arc<dyn AgentTool>,
    description: String,
    tool_call_id: String,
    log: CallLog,
    publish: Arc<dyn Fn() + Send + Sync>,
    ctx: Option<Arc<dyn ExtensionToolContext>>,
    clock: dpi_ai::Clock,
) -> FnTool {
    let name = tool.name().to_owned();
    codemode_tool(name, {
        let tool = Arc::clone(&tool);
        move |args, tool_context: ToolContext| {
            let tool = Arc::clone(&tool);
            let log = log.clone();
            let publish = Arc::clone(&publish);
            let tool_call_id = tool_call_id.clone();
            let ctx = ctx.clone();
            let clock = clock.clone();
            async move {
                let position = log.start(CodemodeNestedCall {
                    id: format!("{tool_call_id}/?"),
                    name: tool.name().to_owned(),
                    args: preview_args(args.as_ref()),
                    status: CodemodeNestedCallStatus::Running,
                    ..CodemodeNestedCall::default()
                });
                publish();
                let started = clock.monotonic_ms();
                let Some(ctx) = ctx else {
                    return Err(ToolError::new("Tool calls need a session"));
                };
                let arguments = args
                    .as_ref()
                    .map(|value| JsonValue::from(value.clone()))
                    .unwrap_or(JsonValue::Null);
                let outcome = ctx
                    .execute_tool(
                        tool.name(),
                        arguments,
                        // The nested call inherits the codemode call's signal from the host, which is the
                        // same cancellation the script's own signal carries; a second token would need a
                        // second bridge for no behaviour.
                        ExecuteToolOptions {
                            signal: None,
                            on_update: None,
                        },
                    )
                    .await;
                let elapsed = clock.monotonic_ms() - started;
                let cancelled = tool_context.signal.is_cancelled();
                let error_text = text_of(&outcome.result);
                let is_error = outcome.result.is_error == Some(true);
                let call_id = outcome.tool_call_id.clone();
                log.update(position, |call| {
                    call.id = call_id;
                    call.duration_ms = Some(elapsed);
                    if is_error {
                        call.status = if cancelled {
                            CodemodeNestedCallStatus::Cancelled
                        } else {
                            CodemodeNestedCallStatus::Error
                        };
                        call.error = Some(truncate_text(
                            &if error_text.is_empty() {
                                format!("Tool \"{}\" failed", tool.name())
                            } else {
                                error_text
                            },
                            ERROR_PREVIEW_CHARS,
                        ));
                    } else {
                        call.status = CodemodeNestedCallStatus::Ok;
                    }
                });
                publish();
                to_script_value(tool.as_ref(), &outcome)
            }
        }
    })
    .description(description)
    .input_schema(serde_json::Value::from(JsonValue::Object(
        tool.parameters().clone(),
    )))
    .output_schema(tool.output_schema().map_or_else(
        || serde_json::Value::from(JsonValue::String("string".to_owned())),
        |schema| serde_json::Value::from(JsonValue::Object(schema.clone())),
    ))
}

/// Whether `query` names the namespace: its name or one of its aliases, as written or as the same
/// script identifier (`dev-radius` and `dev_radius` are both `dev_radius`).
fn is_namespace_name(namespace: &ToolNamespace, query: &str) -> bool {
    let query_id = to_identifier(query);
    std::iter::once(&namespace.name)
        .chain(namespace.aliases.iter())
        .any(|name| name == query || to_identifier(name) == query_id)
}

/// `searchTools()`, `describeTool()` and `describeNamespace()`: ranked search and lookup over the
/// script's nested tools and their namespaces.
fn create_discovery_globals(
    tools: &[Arc<dyn AgentTool>],
    samples: &BTreeMap<String, String>,
    options: &CodemodeToolOptions,
) -> Vec<FnTool> {
    let ranker = Bm25Ranker::with_defaults();
    let tools: Arc<Vec<Arc<dyn AgentTool>>> = Arc::new(tools.to_vec());
    let samples: Arc<BTreeMap<String, String>> = Arc::new(samples.clone());
    let namespace_of: crate::extensions::codemode::tool::ToolNamespaceLookup = {
        let get = options.get_tool_namespace.clone();
        Arc::new(move |name: &str| get.as_ref().and_then(|get| get(name)))
    };

    let search_tools = {
        let tools = Arc::clone(&tools);
        let samples = Arc::clone(&samples);
        let namespace_of = Arc::clone(&namespace_of);
        codemode_tool("searchTools", move |args, _context| {
            let tools = Arc::clone(&tools);
            let samples = Arc::clone(&samples);
            let namespace_of = Arc::clone(&namespace_of);
            async move {
                let arguments = args.as_ref().and_then(serde_json::Value::as_array);
                let query = arguments
                    .and_then(|arguments| arguments.first())
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| ToolError::new("searchTools() expects a query string"))?
                    .to_owned();
                let search_options = arguments.and_then(|arguments| arguments.get(1));
                let limit = match search_options.and_then(|options| options.get("limit")) {
                    None => DEFAULT_TOOL_SEARCH_LIMIT,
                    Some(serde_json::Value::Number(number)) => {
                        let value = number.as_f64().unwrap_or(0.0);
                        if value.fract() != 0.0 || value <= 0.0 {
                            return Err(ToolError::new(
                                "searchTools() limit must be a positive integer",
                            ));
                        }
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        {
                            value as usize
                        }
                    }
                    Some(_) => {
                        return Err(ToolError::new(
                            "searchTools() limit must be a positive integer",
                        ));
                    }
                };
                let namespace = match search_options.and_then(|options| options.get("namespace")) {
                    Some(serde_json::Value::String(namespace)) => Some(namespace.clone()),
                    Some(serde_json::Value::Null) | None => None,
                    Some(_) => {
                        return Err(ToolError::new("searchTools() namespace must be a string"));
                    }
                };
                let documents: Vec<_> = tools
                    .iter()
                    .filter_map(|tool| {
                        let tool_namespace = namespace_of(tool.name());
                        if let Some(query) = namespace.as_deref()
                            && !tool_namespace
                                .as_ref()
                                .is_some_and(|namespace| is_namespace_name(namespace, query))
                        {
                            return None;
                        }
                        Some(create_tool_search_document(
                            tool.name(),
                            tool.description(),
                            tool.parameters(),
                            tool_namespace.as_ref(),
                        ))
                    })
                    .collect();
                let matches = ranker.rank(&query, &documents, limit);
                Ok(Some(serde_json::Value::from(JsonValue::Array(
                    matches
                        .iter()
                        .map(|matched| {
                            let mut entry = JsonObject::default();
                            entry.insert("name", JsonValue::String(to_identifier(&matched.name)));
                            entry.insert(
                                "description",
                                JsonValue::String(
                                    samples.get(&matched.name).cloned().unwrap_or_default(),
                                ),
                            );
                            JsonValue::Object(entry)
                        })
                        .collect(),
                ))))
            }
        })
        .spread()
    };

    let describe_tool = {
        let tools = Arc::clone(&tools);
        let samples = Arc::clone(&samples);
        codemode_tool("describeTool", move |args, _context| {
            let tools = Arc::clone(&tools);
            let samples = Arc::clone(&samples);
            async move {
                let name = args
                    .as_ref()
                    .and_then(serde_json::Value::as_array)
                    .and_then(|arguments| arguments.first())
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| ToolError::new("describeTool() expects a tool name"))?
                    .to_owned();
                let found = tools
                    .iter()
                    .find(|tool| tool.name() == name || to_identifier(tool.name()) == name);
                Ok(found
                    .and_then(|tool| samples.get(tool.name()).cloned())
                    .map(serde_json::Value::String))
            }
        })
        .spread()
    };

    let describe_namespace = {
        let tools = Arc::clone(&tools);
        let namespace_of = Arc::clone(&namespace_of);
        codemode_tool("describeNamespace", move |args, _context| {
            let tools = Arc::clone(&tools);
            let namespace_of = Arc::clone(&namespace_of);
            async move {
                let name = args
                    .as_ref()
                    .and_then(serde_json::Value::as_array)
                    .and_then(|arguments| arguments.first())
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| ToolError::new("describeNamespace() expects a namespace name"))?
                    .to_owned();
                let mut found: Option<ToolNamespace> = None;
                let mut names = Vec::new();
                for tool in tools.iter() {
                    let Some(namespace) = namespace_of(tool.name()) else {
                        continue;
                    };
                    if !is_namespace_name(&namespace, &name) {
                        continue;
                    }
                    if found.is_none() {
                        found = Some(namespace);
                    }
                    names.push(JsonValue::String(to_identifier(tool.name())));
                }
                let Some(namespace) = found else {
                    return Ok(None);
                };
                let mut object = JsonObject::default();
                object.insert("name", JsonValue::String(namespace.name));
                if let Some(description) = namespace.description {
                    object.insert("description", JsonValue::String(description));
                }
                if let Some(instructions) = namespace.instructions {
                    object.insert("instructions", JsonValue::String(instructions));
                }
                object.insert("tools", JsonValue::Array(names));
                Ok(Some(serde_json::Value::from(JsonValue::Object(object))))
            }
        })
        .spread()
    };

    vec![search_tools, describe_tool, describe_namespace]
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_codemode::OutputItem;

    #[test]
    fn a_run_of_text_items_is_joined_with_newlines_between_them() {
        let items = vec![
            OutputItem::text("one"),
            OutputItem::text("two"),
            OutputItem::image("Zm9v", "image/png"),
            OutputItem::text("three"),
        ];
        let joined = join_adjacent_text(&items);
        assert_eq!(joined.len(), 3);
        assert_eq!(joined[0], OutputItem::text("one\ntwo"));
        assert_eq!(joined[1], OutputItem::image("Zm9v", "image/png"));
        assert_eq!(joined[2], OutputItem::text("three"));
    }

    #[test]
    fn a_part_that_already_ends_a_line_gets_no_extra_newline() {
        let items = vec![OutputItem::text("one\n"), OutputItem::text("two")];
        assert_eq!(
            join_adjacent_text(&items),
            vec![OutputItem::text("one\ntwo")]
        );
    }

    #[test]
    fn several_text_items_are_numbered_and_console_lines_follow() {
        let items = vec![
            OutputItem::text("a"),
            OutputItem::console("log"),
            OutputItem::text("b"),
        ];
        let formatted = format_output(&items);
        assert_eq!(
            formatted,
            vec![
                OutputItem::text("==> text 1/2 <==\na"),
                OutputItem::text("==> text 2/2 <==\nb"),
                OutputItem::text("<console_output>\nlog\n</console_output>"),
            ]
        );
    }

    #[test]
    fn one_text_item_gets_no_heading() {
        assert_eq!(
            format_output(&[OutputItem::text("only")]),
            vec![OutputItem::text("only")]
        );
    }

    #[test]
    fn truncation_keeps_the_head_and_the_tail_and_names_the_count() {
        let truncated = truncate_output(vec![OutputItem::text("x".repeat(400))], 10);
        let OutputItem::Text { text, .. } = &truncated.items[0] else {
            panic!("the first item is text");
        };
        assert!(text.starts_with("Warning: truncated output (original token count: 100)"));
        assert!(text.contains("Total output lines: 1"));
        assert!(text.contains("tokens truncated"));
        assert!(truncated.full_output_path.is_some());
    }

    #[test]
    fn a_short_output_is_not_touched() {
        let items = vec![OutputItem::text("short")];
        let truncated = truncate_output(items.clone(), 10);
        assert_eq!(truncated.items, items);
        assert_eq!(truncated.full_output_path, None);
    }

    #[test]
    fn a_provider_that_is_not_a_string_is_refused() {
        assert_eq!(to_provider(None), Ok(None));
        assert_eq!(
            to_provider(Some(&JsonValue::String("x".to_owned()))),
            Ok(Some("x".to_owned()))
        );
        assert!(to_provider(Some(&JsonValue::Bool(true))).is_err());
    }

    #[test]
    fn an_unknown_model_type_lists_the_three_names() {
        assert_eq!(
            to_model_type(Some(&JsonValue::String("vision".to_owned()))).unwrap_err(),
            "Unknown model type \"vision\". Use \"chat\", \"image\", or \"classifier\"."
        );
    }

    #[test]
    fn a_classifier_context_without_questions_is_refused_with_the_shape() {
        let context = JsonValue::from(serde_json::json!({ "state": {}, "questions": {} }));
        let error = check_classifier_context(Some(&context), "/pkg/docs/codemode.md").unwrap_err();
        assert!(
            error.starts_with(
                "models.classify() context.questions must map question IDs to questions, got {}."
            ),
            "got {error}"
        );
        assert!(error.contains("See \"Classify\" in /pkg/docs/codemode.md."));
    }

    #[test]
    fn a_score_question_needs_a_non_empty_string_list() {
        let context = JsonValue::from(serde_json::json!({
            "state": {},
            "questions": { "q": { "type": "score", "instructions": "x", "criteria": [] } }
        }));
        let error = check_classifier_context(Some(&context), "/d").unwrap_err();
        assert!(error.contains("context.questions.q is a \"score\" question"));
    }

    #[test]
    fn an_image_context_needs_a_non_empty_input() {
        let context = JsonValue::from(serde_json::json!({ "prompt": "a cat" }));
        let error = check_images_context(Some(&context), "/d").unwrap_err();
        assert!(
            error.starts_with(
                "models.generateImages() context.input must be a non-empty array of blocks, got undefined."
            ),
            "got {error}"
        );
    }

    #[test]
    fn an_unknown_image_option_is_refused_by_name() {
        let options = JsonValue::from(serde_json::json!({ "apiKey": "x" }));
        let error = check_images_options(Some(&options), "/d").unwrap_err();
        assert!(error.contains("does not accept options.apiKey"));
    }

    #[test]
    fn image_options_are_trimmed() {
        let options = JsonValue::from(serde_json::json!({ "size": "  2x2  " }));
        let checked = check_images_options(Some(&options), "/d")
            .expect("valid options")
            .expect("some options");
        assert_eq!(checked.size.as_deref(), Some("2x2"));
        assert_eq!(checked.aspect_ratio, None);
    }

    #[test]
    fn a_store_write_is_read_from_the_branch_in_order() {
        fn entry(set: &[(&str, JsonValue)], delete: &[&str]) -> SessionEntry {
            let mut values = JsonObject::default();
            for (key, value) in set {
                values.insert(*key, value.clone());
            }
            let mut data = JsonObject::default();
            data.insert("set", JsonValue::Object(values));
            data.insert(
                "delete",
                JsonValue::Array(
                    delete
                        .iter()
                        .map(|key| JsonValue::String((*key).to_owned()))
                        .collect(),
                ),
            );
            let mut members = JsonObject::default();
            members.insert(
                "customType",
                JsonValue::String(CODEMODE_STORE_ENTRY_TYPE.to_owned()),
            );
            members.insert("data", JsonValue::Object(data));
            SessionEntry::Message {
                id: "e".to_owned(),
                message: AgentMessage::Custom(CustomAgentMessage::with_data(
                    "custom",
                    JsonValue::Object(members),
                )),
            }
        }
        let branch = vec![
            entry(&[("a", JsonValue::Bool(true))], &[]),
            entry(&[("b", JsonValue::Bool(true))], &["a"]),
        ];
        let store = read_codemode_store(&branch);
        assert_eq!(store.get("a"), None);
        assert_eq!(store.get("b"), Some(&JsonValue::Bool(true)));
    }
    // ---- the `models` namespace ----

    use dpi_ai_core::{JsNumber, Model, UsageCost};

    /// A model source that answers without a provider: what these tests check is the resolution, the
    /// context checks and the row, not the catalog.
    struct FakeModels {
        /// The types the one model answers for.
        types: Vec<ModelType>,
        /// What a `classify`/`generateImages` call resolves to.
        outcome: ModelCallOutcome,
    }

    #[async_trait::async_trait]
    impl CodemodeModelCalls for FakeModels {
        fn models_of_type(&self, model_type: ModelType, _provider: Option<&str>) -> Vec<AnyModel> {
            if self.types.contains(&model_type) {
                vec![fake_model()]
            } else {
                Vec::new()
            }
        }

        async fn available_of_type(
            &self,
            model_type: ModelType,
            provider: Option<&str>,
        ) -> Vec<AnyModel> {
            self.models_of_type(model_type, provider)
        }

        fn model_of_type(
            &self,
            model_type: ModelType,
            provider: &str,
            id: &str,
        ) -> Option<AnyModel> {
            (self.types.contains(&model_type) && provider == "synthetic" && id == "chat-model")
                .then(fake_model)
        }

        async fn classify(
            &self,
            _model: &AnyModel,
            _context: &ClassifierContext,
        ) -> Result<ModelCallOutcome, String> {
            Ok(self.outcome.clone())
        }

        async fn generate_images(
            &self,
            _model: &AnyModel,
            _context: &ImagesContext,
            _options: Option<&JsonValue>,
        ) -> Result<ModelCallOutcome, String> {
            Ok(self.outcome.clone())
        }
    }

    fn fake_model() -> AnyModel {
        AnyModel::Chat(Model {
            id: "chat-model".to_owned(),
            name: "Chat Model".to_owned(),
            provider: "synthetic".into(),
            ..Model::default()
        })
    }

    fn usage(cost: f64) -> Usage {
        Usage {
            input: JsNumber::new(10.0),
            output: JsNumber::new(5.0),
            total_tokens: JsNumber::new(15.0),
            cost: UsageCost {
                total: JsNumber::new(cost),
                ..UsageCost::default()
            },
            ..Usage::default()
        }
    }

    fn model_script() -> ModelScript {
        ModelScript {
            tool_call_id: "call-1".to_owned(),
            log: CallLog::default(),
            publish: Arc::new(|| {}),
            account: ModelAccount::default(),
            clock: dpi_ai::Clock::host(),
            limiter: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_MODEL_CALLS)),
        }
    }

    fn classifier_context() -> serde_json::Value {
        serde_json::json!({
            "state": {},
            "questions": {
                "q": {
                    "type": "bool",
                    "instructions": "Is it good?",
                    "criteria": { "true": "good", "false": "bad" }
                }
            }
        })
    }

    /// Calls one global the way the sandbox does: spread arguments as one JSON array.
    async fn run_global(
        globals: &[FnTool],
        name: &str,
        args: serde_json::Value,
    ) -> Result<Option<serde_json::Value>, ToolError> {
        let global = globals
            .iter()
            .find(|global| dpi_codemode::Tool::name(*global) == name)
            .unwrap_or_else(|| panic!("{name} is registered"));
        let canceller = dpi_codemode::Canceller::new();
        dpi_codemode::Tool::execute(
            global,
            Some(args),
            ToolContext {
                signal: canceller.token(),
            },
        )
        .await
    }

    fn model_arg() -> serde_json::Value {
        serde_json::json!({ "provider": "synthetic", "id": "chat-model" })
    }

    #[tokio::test]
    async fn a_model_argument_without_provider_or_id_is_refused() {
        let globals = create_model_globals(
            Arc::new(FakeModels {
                types: vec![ModelType::Classifier],
                outcome: ModelCallOutcome {
                    result: serde_json::Value::Null,
                    stop_reason: ModelCallStop::Stop,
                    error_message: None,
                    usage: None,
                    images: 0,
                },
            }),
            model_script(),
            "/docs/codemode.md".to_owned(),
        );
        let error = run_global(&globals, "models.classify", serde_json::json!([{}]))
            .await
            .expect_err("an empty model is refused");
        assert_eq!(
            error.message,
            "models.classify() expects a classifier model as its first argument, got {}. List the classifier models you can use with models.getAvailableOfType(\"classifier\")."
        );
    }

    #[tokio::test]
    async fn an_absent_model_argument_says_where_an_undefined_comes_from() {
        let globals = create_model_globals(
            Arc::new(FakeModels {
                types: vec![ModelType::Classifier],
                outcome: ModelCallOutcome {
                    result: serde_json::Value::Null,
                    stop_reason: ModelCallStop::Stop,
                    error_message: None,
                    usage: None,
                    images: 0,
                },
            }),
            model_script(),
            "/d".to_owned(),
        );
        let error = run_global(&globals, "models.classify", serde_json::json!([]))
            .await
            .expect_err("no model is refused");
        assert_eq!(
            error.message,
            "models.classify() expects a classifier model as its first argument, got undefined. models.getModelOfType() returns undefined for an unknown provider or id. List the classifier models you can use with models.getAvailableOfType(\"classifier\")."
        );
    }

    #[tokio::test]
    async fn a_model_of_the_wrong_type_names_the_type_it_is() {
        let globals = create_model_globals(
            Arc::new(FakeModels {
                types: vec![ModelType::Chat],
                outcome: ModelCallOutcome {
                    result: serde_json::Value::Null,
                    stop_reason: ModelCallStop::Stop,
                    error_message: None,
                    usage: None,
                    images: 0,
                },
            }),
            model_script(),
            "/d".to_owned(),
        );
        let error = run_global(
            &globals,
            "models.classify",
            serde_json::json!([model_arg(), classifier_context()]),
        )
        .await
        .expect_err("a chat model is not a classifier");
        assert_eq!(
            error.message,
            "\"synthetic/chat-model\" is a chat model, not a classifier model. List the classifier models you can use with models.getAvailableOfType(\"classifier\")."
        );
    }

    #[tokio::test]
    async fn an_unknown_model_is_named_and_the_list_is_suggested() {
        let globals = create_model_globals(
            Arc::new(FakeModels {
                types: vec![ModelType::Chat],
                outcome: ModelCallOutcome {
                    result: serde_json::Value::Null,
                    stop_reason: ModelCallStop::Stop,
                    error_message: None,
                    usage: None,
                    images: 0,
                },
            }),
            model_script(),
            "/d".to_owned(),
        );
        let error = run_global(
            &globals,
            "models.generateImages",
            serde_json::json!([
                { "provider": "nope", "id": "missing" },
                { "input": [{ "type": "text", "text": "a cat" }] }
            ]),
        )
        .await
        .expect_err("an unknown model is refused");
        assert_eq!(
            error.message,
            "Unknown image model \"nope/missing\". List the image models you can use with models.getAvailableOfType(\"image\")."
        );
    }

    #[tokio::test]
    async fn get_model_of_type_names_the_arity_it_wants() {
        let globals = create_model_globals(
            Arc::new(FakeModels {
                types: vec![ModelType::Chat],
                outcome: ModelCallOutcome {
                    result: serde_json::Value::Null,
                    stop_reason: ModelCallStop::Stop,
                    error_message: None,
                    usage: None,
                    images: 0,
                },
            }),
            model_script(),
            "/d".to_owned(),
        );
        let error = run_global(
            &globals,
            "models.getModelOfType",
            serde_json::json!(["classifier"]),
        )
        .await
        .expect_err("one argument is not three strings");
        assert_eq!(
            error.message,
            "models.getModelOfType(type, provider, id) expects three strings, got (a string). The provider and the id are separate arguments, for example models.getModelOfType(\"classifier\", \"typesafe\", \"jev-latest\")."
        );
    }

    #[tokio::test]
    async fn a_classifier_call_records_its_row_and_its_usage() {
        let script = model_script();
        let globals = create_model_globals(
            Arc::new(FakeModels {
                types: vec![ModelType::Classifier],
                outcome: ModelCallOutcome {
                    result: serde_json::json!({ "answers": {} }),
                    stop_reason: ModelCallStop::Stop,
                    error_message: None,
                    usage: Some(usage(0.25)),
                    images: 0,
                },
            }),
            script.clone(),
            "/d".to_owned(),
        );
        let value = run_global(
            &globals,
            "models.classify",
            serde_json::json!([model_arg(), classifier_context()]),
        )
        .await
        .expect("the call runs");
        assert_eq!(value, Some(serde_json::json!({ "answers": {} })));

        let calls = script.log.snapshot();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call-1/models.classify/1");
        assert_eq!(calls[0].name, "models.classify");
        // Only the model, never the prompt.
        assert_eq!(calls[0].args, "synthetic/chat-model");
        assert_eq!(calls[0].status, CodemodeNestedCallStatus::Ok);
        assert!(calls[0].duration_ms.is_some());
        assert_eq!(calls[0].cost, Some(0.25));
        assert_eq!(calls[0].error, None);
        assert_eq!(script.account.usage(), Some(usage(0.25)));
    }

    #[tokio::test]
    async fn a_failed_model_call_records_an_error_row() {
        let script = model_script();
        let globals = create_model_globals(
            Arc::new(FakeModels {
                types: vec![ModelType::Classifier],
                outcome: ModelCallOutcome {
                    result: serde_json::json!({ "answers": {} }),
                    stop_reason: ModelCallStop::Error,
                    error_message: Some("the provider refused".to_owned()),
                    usage: None,
                    images: 0,
                },
            }),
            script.clone(),
            "/d".to_owned(),
        );
        run_global(
            &globals,
            "models.classify",
            serde_json::json!([model_arg(), classifier_context()]),
        )
        .await
        .expect("an error result is still a result");
        let calls = script.log.snapshot();
        assert_eq!(calls[0].status, CodemodeNestedCallStatus::Error);
        assert_eq!(calls[0].error.as_deref(), Some("the provider refused"));
        assert_eq!(calls[0].cost, None);
    }

    #[tokio::test]
    async fn an_image_call_counts_the_images_the_script_did_not_show() {
        let script = model_script();
        let globals = create_model_globals(
            Arc::new(FakeModels {
                types: vec![ModelType::Image],
                outcome: ModelCallOutcome {
                    result: serde_json::json!({ "output": [{ "type": "image" }, { "type": "image" }] }),
                    stop_reason: ModelCallStop::Stop,
                    error_message: None,
                    usage: Some(usage(0.5)),
                    images: 2,
                },
            }),
            script.clone(),
            "/d".to_owned(),
        );
        let value = run_global(
            &globals,
            "models.generateImages",
            serde_json::json!([
                model_arg(),
                { "input": [{ "type": "text", "text": "a cat" }] },
                { "size": "2K" }
            ]),
        )
        .await
        .expect("the call runs");
        assert_eq!(
            value,
            Some(serde_json::json!({ "output": [{ "type": "image" }, { "type": "image" }] }))
        );
        assert_eq!(script.account.generated_images(), 2);
        let calls = script.log.snapshot();
        assert_eq!(calls[0].id, "call-1/models.generateImages/1");
        assert_eq!(calls[0].args, "synthetic/chat-model");
        assert_eq!(calls[0].status, CodemodeNestedCallStatus::Ok);
        assert_eq!(
            generated_images_note(2, false).as_deref(),
            Some(
                "Note: models.generateImages() returned 2 images that the script did not show. Show each image block of result.output with image(block)."
            )
        );
        assert_eq!(generated_images_note(1, true), None);
        assert_eq!(generated_images_note(0, false), None);
    }
}
