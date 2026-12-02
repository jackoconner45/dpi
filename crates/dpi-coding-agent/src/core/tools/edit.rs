// The edit tool: exact-text replacement of one file, with a diff as its details.
//
// `core/tools/edit.ts` (221 lines). The tool itself is thin - validate, read, apply, diff, write - and
// the decisions live in [`crate::core::tools::edit_diff`]. What this module owns is the order of the
// operations, because the order is what a caller observes:
//
//   * **The diff is computed before the write**, so a diff that cannot be computed cannot leave a
//     half-edited file behind.
//   * **The abort signal is checked after every await, never by a listener**, so a cancelled call
//     cannot release the per-file mutation queue while a write is still in flight.
//   * **The write splices into the original text**, so lines the edit does not touch keep their line
//     endings. A file with any CR writes the original's bytes around the change instead of the
//     normalized text the match ran on.
//
// ## Argument repair
//
// `prepareEditArguments` accepts three shapes the original's schema does not: `edits` as a JSON
// *string* (Opus 4.6 and GLM-5.1 send one), `edits` as a single edit object, and the pre-`edits` form
// with `oldText`/`newText` at the top level. It runs before validation, which is why it lives in the
// wrapper's `prepare_arguments` slot rather than in `execute`.

use std::path::Path;
use std::sync::Arc;

use dpi_agent::{AgentToolResult, ToolFailure};
use dpi_ai_core::{
    ConstrainedSampling, ConstrainedSamplingConfig, Extra, JsonObject, JsonValue, SchemaStrictness,
};

use crate::core::tools::edit_diff::{
    Edit, EditDiff, apply_edits_to_normalized_content, apply_replacements_to_original,
    generate_edit_diff, normalize_to_lf,
};
use crate::core::tools::tool_definition_wrapper::{
    ExecutableTool, PrepareArgumentsFn, ToolExecuteFn, ToolInvocation,
};
use crate::extensions::tool_definition::{RenderShell, ToolDefinition};
use crate::file_mutation_queue::with_file_mutation_queue;
use crate::path_utils::resolve_to_cwd;
use crate::text::split_bom;
use crate::typebox::{Schema, required};

/// One targeted replacement in the tool's arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceEdit {
    /// Exact text for one targeted replacement: unique in the original and disjoint from the others.
    pub old_text: String,
    /// What to put in its place.
    pub new_text: String,
}

/// What the edit tool reports as its details, `EditToolDetails`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditToolDetails {
    /// A display-oriented diff of the change.
    pub diff: String,
    /// A standard unified patch of the change.
    pub patch: String,
    /// The new file's line number of the first change, for editor navigation.
    pub first_changed_line: Option<usize>,
}

impl EditToolDetails {
    /// The details as the result carries them, with the member names the original writes.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::new();
        object.insert("diff", self.diff.clone());
        object.insert("patch", self.patch.clone());
        if let Some(line) = self.first_changed_line {
            object.insert("firstChangedLine", line as u64);
        }
        JsonValue::Object(object)
    }
}

/// The text the system prompt's Available-tools section shows for this tool.
pub const EDIT_TOOL_SNIPPET: &str = "Make precise file edits with exact text replacement, including multiple disjoint edits in one call";

/// The Guidelines bullets the tool contributes while it is active.
pub const EDIT_TOOL_GUIDELINES: [&str; 2] = [
    "Use edit for targeted changes. Batch changes to one file in a single call.",
    "Each edits[].oldText must exactly and uniquely match the original file. Keep matches short and non-overlapping; merge nearby changes without including large unchanged regions.",
];

/// The `edits[]` member schema.
#[must_use]
pub fn replace_edit_schema() -> Schema {
    Schema::object(vec![
        required(
            "oldText",
            Schema::string().described(
                "Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call.",
            ),
        ),
        required(
            "newText",
            Schema::string().described("Replacement text for this targeted edit."),
        ),
    ])
}

/// The tool's parameter schema.
#[must_use]
pub fn edit_schema() -> Schema {
    Schema::object(vec![
        required(
            "path",
            Schema::string().described("Path to the file to edit (relative or absolute)"),
        ),
        required(
            "edits",
            Schema::array(replace_edit_schema()).described(
                "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.",
            ),
        ),
    ])
}

/// The tool's description, as the model reads it.
pub const EDIT_TOOL_DESCRIPTION: &str = "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes.";

/// A file the tool edits, with the operations the original lets a caller replace.
///
/// The original's `EditOperations` exists so an extension can delegate to a remote filesystem; the
/// trait is that seam, and [`LocalEditOperations`] is the default.
pub trait EditOperations: Send + Sync {
    /// The file's bytes, decoded as UTF-8.
    fn read_file(&self, absolute_path: &Path) -> std::io::Result<Vec<u8>>;
    /// Checks that the file is readable and writable.
    fn access(&self, absolute_path: &Path) -> std::io::Result<()>;
    /// Writes the file's new content.
    fn write_file(&self, absolute_path: &Path, content: &str) -> std::io::Result<()>;
}

/// The local filesystem, `defaultEditOperations`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalEditOperations;

impl EditOperations for LocalEditOperations {
    fn read_file(&self, absolute_path: &Path) -> std::io::Result<Vec<u8>> {
        std::fs::read(absolute_path)
    }

    fn access(&self, absolute_path: &Path) -> std::io::Result<()> {
        // `access(path, R_OK | W_OK)`: a readable file on a read-only volume must fail here rather
        // than at the write, so the model is told the file cannot be edited.
        let metadata = std::fs::metadata(absolute_path)?;
        if metadata.permissions().readonly() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "read-only",
            ));
        }
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(absolute_path)
            .map(|_| ())
    }

    fn write_file(&self, absolute_path: &Path, content: &str) -> std::io::Result<()> {
        std::fs::write(absolute_path, content)
    }
}

/// Options a caller may pass, `EditToolOptions`.
#[derive(Default)]
pub struct EditToolOptions {
    /// Custom operations. Default: the local filesystem.
    pub operations: Option<Arc<dyn EditOperations>>,
}

impl std::fmt::Debug for EditToolOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EditToolOptions")
            .field("operations", &self.operations.is_some())
            .finish()
    }
}

/// Whether a value is an `{oldText, newText}` pair, `isSingleEditInput`.
fn single_edit_input(value: &JsonValue) -> Option<ReplaceEdit> {
    let object = value.as_object()?;
    let old_text = object.get("oldText")?.as_str()?;
    let new_text = object.get("newText")?.as_str()?;
    Some(ReplaceEdit {
        old_text: old_text.to_owned(),
        new_text: new_text.to_owned(),
    })
}

/// Repairs the argument shapes the schema does not accept, `prepareEditArguments`.
///
/// Returns `None` for "unchanged", which is what [`crate::core::tools::tool_definition_wrapper`]'s slot
/// means. The original mutates its argument object in place; a Rust caller gets a replacement, and the
/// difference is only that a caller holding the raw object does not see the repair.
#[must_use]
pub fn prepare_edit_arguments(input: &JsonObject) -> Option<JsonObject> {
    let mut args = input.clone();

    // Some models (Opus 4.6, GLM-5.1) send `edits` as a JSON string instead of an array. Others send a
    // single edit object instead of a one-element array.
    let edits_is_string = args
        .get("edits")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    if let Some(text) = edits_is_string {
        if let Ok(parsed) = JsonValue::parse(&text) {
            match &parsed {
                JsonValue::Array(_) => args.insert("edits", parsed),
                _ => {
                    if let Some(single) = single_edit_input(&parsed) {
                        args.insert("edits", JsonValue::Array(vec![edit_to_json(&single)]));
                    }
                }
            }
        }
    } else if let Some(single) = args.get("edits").and_then(single_edit_input) {
        args.insert("edits", JsonValue::Array(vec![edit_to_json(&single)]));
    }

    // The pre-`edits` form: `oldText`/`newText` at the top level, appended to any `edits` array.
    let legacy_old = args
        .get("oldText")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let legacy_new = args
        .get("newText")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let (Some(old_text), Some(new_text)) = (legacy_old, legacy_new) else {
        return changed(input, args);
    };
    let mut edits: Vec<JsonValue> = match args.get("edits") {
        Some(JsonValue::Array(values)) => values.clone(),
        _ => Vec::new(),
    };
    edits.push(edit_to_json(&ReplaceEdit { old_text, new_text }));
    args.insert("edits", JsonValue::Array(edits));
    args.remove("oldText");
    args.remove("newText");
    changed(input, args)
}

/// `Some(args)` when the repair changed anything, `None` when it did not.
fn changed(original: &JsonObject, repaired: JsonObject) -> Option<JsonObject> {
    (repaired != *original).then_some(repaired)
}

/// An edit as the `edits[]` schema's object.
fn edit_to_json(edit: &ReplaceEdit) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("oldText", edit.old_text.clone());
    object.insert("newText", edit.new_text.clone());
    JsonValue::Object(object)
}

/// The edits a validated argument object carries.
///
/// A missing `edits` is `None` rather than an empty list, because the tool's own validator is what
/// reports "at least one replacement" - the schema only says the member is an array, and the original
/// validates the length itself.
#[must_use]
pub fn read_edits(arguments: &JsonValue) -> Option<Vec<ReplaceEdit>> {
    let values = arguments.get("edits")?.as_array()?;
    let mut edits = Vec::with_capacity(values.len());
    for value in values {
        edits.push(single_edit_input(value)?);
    }
    Some(edits)
}

/// Rejects `edits` that is not a non-empty array, `validateEditInput`.
fn validate_edits(edits: Option<&Vec<ReplaceEdit>>) -> Result<Vec<Edit>, EditError> {
    match edits {
        Some(edits) if !edits.is_empty() => Ok(edits
            .iter()
            .map(|edit| Edit {
                old_text: edit.old_text.clone(),
                new_text: edit.new_text.clone(),
            })
            .collect()),
        _ => Err(EditError(
            "Edit tool input is invalid. edits must contain at least one replacement.".to_owned(),
        )),
    }
}

/// The validation failure the tool reports, named so the message is written once.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EditError(String);

/// Runs the tool's body, which the definition's `execute` is.
///
/// Split out from the closure so the body is readable and so a test can call it without building an
/// `ExecutableTool`.
pub async fn execute_edit(
    cwd: &str,
    operations: &dyn EditOperations,
    invocation: ToolInvocation,
) -> Result<AgentToolResult, ToolFailure> {
    let path = invocation
        .arguments
        .get("path")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_owned();
    let edits = validate_edits(read_edits(&invocation.arguments).as_ref())
        .map_err(|error| ToolFailure::new(error.0))?;
    let effective_cwd = invocation
        .context
        .as_ref()
        .map_or_else(|| cwd.to_owned(), |context| context.cwd().to_owned());
    let absolute_path = resolve_to_cwd(&path, &effective_cwd);
    let signal = invocation.signal.clone();

    let outcome = with_file_mutation_queue(Path::new(&absolute_path), || async {
        // Do not reject from an abort listener here: that would release the mutation queue while a
        // filesystem operation may still finish. Checking the flag after each step observes the same
        // aborts and keeps the queue locked until the current operation has settled.
        let throw_if_aborted = || {
            if signal.is_cancelled() {
                Err(ToolFailure::new("Operation aborted"))
            } else {
                Ok(())
            }
        };

        throw_if_aborted()?;

        // Check that the file exists and is writable.
        if let Err(error) = operations.access(Path::new(&absolute_path)) {
            throw_if_aborted()?;
            // `error instanceof Error && "code" in error ? \`Error code: ${error.code}\` : String(error)`
            let detail = match crate::core::tools::edit_diff::io_error_code(&error) {
                Some(code) => format!("Error code: {code}"),
                None => error.to_string(),
            };
            return Err(ToolFailure::new(format!(
                "Could not edit file: {path}. {detail}."
            )));
        }
        throw_if_aborted()?;

        let buffer = operations
            .read_file(Path::new(&absolute_path))
            .map_err(|error| ToolFailure::new(error.to_string()))?;
        let raw_content = String::from_utf8_lossy(&buffer).into_owned();
        throw_if_aborted()?;

        // The BOM is stripped before matching: a model will not include an invisible one in oldText.
        let split = split_bom(&raw_content);
        let bom = split.bom;
        let content = split.text;
        let normalized_content = normalize_to_lf(content);
        let applied = apply_edits_to_normalized_content(&normalized_content, &edits, &path)
            .map_err(|error| ToolFailure::new(error.message))?;
        // Diff before writing, so computing it cannot fail after the write.
        let diff = generate_edit_diff(
            &path,
            &applied.base_content,
            &applied.new_content,
            &applied.replacements,
            4,
        );
        throw_if_aborted()?;

        // Splice into the original, so untouched lines keep their line endings. Without any CR the
        // original equals the normalized text and the normalized result is already final.
        let final_content = if content == normalized_content {
            format!("{bom}{}", applied.new_content)
        } else {
            format!(
                "{bom}{}",
                apply_replacements_to_original(content, &applied.replacements)
            )
        };
        operations
            .write_file(Path::new(&absolute_path), &final_content)
            .map_err(|error| ToolFailure::new(error.to_string()))?;
        throw_if_aborted()?;

        let count = edits.len();
        Ok::<(EditDiff, usize), ToolFailure>((diff, count))
    })
    .await
    .map_err(|error| ToolFailure::new(error.to_string()))?;

    match outcome {
        Ok((diff, count)) => {
            let details = EditToolDetails {
                diff: diff.diff,
                patch: diff.patch,
                first_changed_line: diff.first_changed_line,
            };
            let mut result =
                AgentToolResult::text(format!("Successfully replaced {count} block(s) in {path}."));
            result.details = Some(details.to_json());
            Ok(result)
        }
        Err(failure) => Err(failure),
    }
}

/// The edit tool as an extension declares it, `createEditToolDefinition`.
#[must_use]
pub fn create_edit_tool_definition(cwd: &str, options: EditToolOptions) -> ExecutableTool {
    let operations = options
        .operations
        .unwrap_or_else(|| Arc::new(LocalEditOperations));
    let definition = {
        let mut definition = ToolDefinition::new("edit", EDIT_TOOL_DESCRIPTION, edit_schema());
        definition.prompt_snippet = Some(EDIT_TOOL_SNIPPET.to_owned());
        definition.prompt_guidelines = EDIT_TOOL_GUIDELINES
            .iter()
            .map(|line| (*line).to_owned())
            .collect();
        // `{ type: "json_schema", strict: "prefer" }`: ask the provider to constrain sampling, which
        // every built-in tool of the original does.
        definition.constrained_sampling = Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: SchemaStrictness::Prefer,
                extra: Extra::new(),
            },
        ));
        definition.render_shell = RenderShell::SelfRendered;
        definition
    };
    let cwd = cwd.to_owned();
    let execute: ToolExecuteFn = Arc::new(move |invocation| {
        let operations = Arc::clone(&operations);
        let cwd = cwd.clone();
        Box::pin(async move { execute_edit(&cwd, operations.as_ref(), invocation).await })
    });
    let prepare: PrepareArgumentsFn = Arc::new(prepare_edit_arguments);
    ExecutableTool::new(definition, execute).with_prepare_arguments(prepare)
}

/// The tool the runtime executes, `createEditTool`.
#[must_use]
pub fn create_edit_tool(cwd: &str, options: EditToolOptions) -> Arc<dyn dpi_agent::AgentTool> {
    create_edit_tool_definition(cwd, options).into_agent_tool()
}
