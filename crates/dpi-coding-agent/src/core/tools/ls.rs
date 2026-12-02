// Listing a directory: entries sorted case-insensitively, directories marked with a trailing `/`.
//
// `core/tools/ls.ts`. The tool is small; the two things worth being exact about are the sort and the
// two limits.
//
//   * **The sort** is `a.toLowerCase().localeCompare(b.toLowerCase())`, not a byte comparison.
//     `dpi_tui::locale_compare` reproduces ICU's root collation for printable ASCII, so `B.txt` and
//     `a.txt` order the way the original orders them (case-insensitively, then by the folded form),
//     and a name that collates equal falls back to the array's own order - which is `readdir`'s, and
//     `readdir` is sorted, so the fallback order is name order too.
//   * **The two limits**: `limit` counts entries, and the byte cap is applied to the joined output
//     afterwards. The entry limit is checked *before* each entry is formatted, so it is the number of
//     pushed entries that matters, and an entry that cannot be `stat`ed is skipped without consuming
//     the limit - which is why a full directory of dangling symlinks reports fewer than `limit` rows.

use std::path::Path;
use std::sync::Arc;

use dpi_agent::{AgentTool, AgentToolResult, ToolFailure};
use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::{
    ConstrainedSampling, ConstrainedSamplingConfig, Extra, JsonObject, JsonValue, SchemaStrictness,
};
use dpi_tui::locale_compare;

use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolExecuteFn, ToolInvocation};

use crate::extensions::tool_definition::ToolDefinition;
use crate::path_utils::{path_exists, resolve_to_cwd};
use crate::truncate::{
    DEFAULT_MAX_BYTES, TruncationOptions, TruncationResult, format_size, truncate_head,
};
use crate::typebox::{Schema, optional};

/// How many entries one call returns before it stops.
const DEFAULT_LIMIT: u64 = 500;

/// `lsToolSystemPromptContribution`.
pub const LS_TOOL_SNIPPET: &str = "List directory contents";

/// `lsToolSystemPromptContribution.guidelines`, which is empty for this tool.
pub const LS_TOOL_GUIDELINES: &[&str] = &[];

/// The tool's parameter schema, `lsSchema`.
#[must_use]
pub fn ls_schema() -> Schema {
    Schema::object(vec![
        optional(
            "path",
            Schema::string().described("Directory to list (default: current directory)"),
        ),
        optional(
            "limit",
            Schema::number().described("Maximum number of entries to return (default: 500)"),
        ),
    ])
}

/// The details ls attaches to a result, `LsToolDetails`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LsToolDetails {
    /// How the output was truncated, when it was.
    pub truncation: Option<TruncationResult>,
    /// The entry limit that was reached, when one was.
    pub entry_limit_reached: Option<u64>,
}

impl LsToolDetails {
    /// The object the tool returns as `details`, or `None` when nothing was truncated.
    #[must_use]
    pub fn to_json(&self) -> Option<JsonValue> {
        if self.truncation.is_none() && self.entry_limit_reached.is_none() {
            return None;
        }
        let mut object = JsonObject::new();
        if let Some(limit) = self.entry_limit_reached {
            object.insert("entryLimitReached", JsonValue::from(limit));
        }
        if let Some(truncation) = &self.truncation {
            object.insert(
                "truncation",
                crate::core::tools::grep::truncation_json(truncation),
            );
        }
        Some(JsonValue::Object(object))
    }
}

/// The filesystem questions ls asks, `LsOperations`.
///
/// `stat` returns `None` where the original's `fsStat` throws, which is the one case the tool
/// distinguishes: a failed `stat` on the directory itself is an error, and on an entry it is a skip.
pub trait LsOperations: Send + Sync {
    /// Whether `absolute_path` exists.
    fn exists(&self, absolute_path: &str) -> bool;

    /// Whether `absolute_path` is a directory, or `None` when it cannot be inspected.
    fn is_directory(&self, absolute_path: &str) -> Option<bool>;

    /// The directory's entry names, or the message of the error that prevented reading it.
    fn read_dir(&self, absolute_path: &str) -> Result<Vec<String>, String>;
}

/// The default operations: the local filesystem.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalLsOperations;

impl LsOperations for LocalLsOperations {
    fn exists(&self, absolute_path: &str) -> bool {
        path_exists(absolute_path)
    }

    fn is_directory(&self, absolute_path: &str) -> Option<bool> {
        std::fs::metadata(absolute_path)
            .ok()
            .map(|metadata| metadata.is_dir())
    }

    fn read_dir(&self, absolute_path: &str) -> Result<Vec<String>, String> {
        let entries = std::fs::read_dir(absolute_path).map_err(|error| error.to_string())?;
        let mut names = Vec::new();
        for entry in entries {
            // An entry that cannot be read is reported as the read failing, which is what a thrown
            // `readdir` would do: the original's loop has no per-entry error case.
            let entry = entry.map_err(|error| error.to_string())?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        // `fs.readdir` answers byte-sorted names; the case-insensitive sort that follows is stable, so
        // names whose folded forms collate equal keep this order, as they do in Node.
        names.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
        Ok(names)
    }
}

/// The tool's options, `LsToolOptions`.
#[derive(Clone, Default)]
pub struct LsToolOptions {
    /// Custom filesystem operations. Default: the local filesystem.
    pub operations: Option<Arc<dyn LsOperations>>,
}

/// `createLsToolDefinition`: the tool as an extension declares it.
#[must_use]
pub fn create_ls_tool_definition(cwd: &str, options: LsToolOptions) -> ExecutableTool {
    let operations = options
        .operations
        .unwrap_or_else(|| Arc::new(LocalLsOperations));
    let definition = {
        let mut definition = ToolDefinition::new("ls", ls_description(), ls_schema());
        definition.prompt_snippet = Some(LS_TOOL_SNIPPET.to_owned());
        definition.constrained_sampling = Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: SchemaStrictness::Prefer,
                extra: Extra::new(),
            },
        ));
        definition.renderer = Some(Arc::new(crate::core::tools::renderers::ls::LsRenderers));
        definition
    };
    let cwd = cwd.to_owned();
    let execute: ToolExecuteFn = Arc::new(move |invocation: ToolInvocation| {
        let operations = Arc::clone(&operations);
        let cwd = cwd.clone();
        Box::pin(async move {
            run_ls(
                &invocation.arguments,
                &cwd,
                operations.as_ref(),
                Some(&invocation.signal),
            )
            .await
        })
    });
    ExecutableTool::new(definition, execute)
}

/// The tool the runtime executes, `createLsTool`.
#[must_use]
pub fn create_ls_tool(cwd: &str, options: LsToolOptions) -> Arc<dyn AgentTool> {
    create_ls_tool_definition(cwd, options).into_agent_tool()
}

/// The description the model reads, with the limits interpolated.
fn ls_description() -> String {
    format!(
        "List directory contents. Returns entries sorted alphabetically, with '/' suffix for directories. Includes dotfiles. Output is truncated to {DEFAULT_LIMIT} entries or {}KB (whichever is hit first).",
        DEFAULT_MAX_BYTES / 1024
    )
}

/// Sorts entry names the way `a.toLowerCase().localeCompare(b.toLowerCase())` does.
///
/// The comparison is ICU root collation on the folded text. `locale_compare` is the crate's port of
/// that for printable ASCII, so a name whose folded form collates equal keeps its original position -
/// `sort` is stable in both languages.
pub fn sort_entry_names(entries: &mut [String]) {
    entries.sort_by(|left, right| locale_compare(&left.to_lowercase(), &right.to_lowercase()));
}

/// The entries with their directory suffix, in sorted order.
///
/// `limit` is applied *after* a successful `stat`, so an entry that cannot be inspected does not
/// consume it. The returned flag is whether a further entry existed to report.
#[must_use]
pub fn format_entries(
    dir_path: &str,
    mut entries: Vec<String>,
    effective_limit: u64,
    operations: &dyn LsOperations,
) -> (Vec<String>, bool) {
    sort_entry_names(&mut entries);
    let mut results: Vec<String> = Vec::new();
    let mut entry_limit_reached = false;
    for entry in entries {
        if results.len() as u64 >= effective_limit {
            entry_limit_reached = true;
            break;
        }
        let full_path = Path::new(dir_path)
            .join(&entry)
            .to_string_lossy()
            .into_owned();
        let suffix = match operations.is_directory(&full_path) {
            Some(true) => "/",
            // A directory that cannot be stat'ed is skipped entirely, which is the original's
            // `continue` in the `catch`.
            None => continue,
            Some(false) => "",
        };
        results.push(format!("{entry}{suffix}"));
    }
    (results, entry_limit_reached)
}

/// The result text for a formatted entry list, with the notices appended.
#[must_use]
pub fn format_output(
    results: &[String],
    effective_limit: u64,
    entry_limit_reached: bool,
) -> (String, LsToolDetails) {
    let raw_output = results.join("\n");
    // There is no separate line limit because entry count is already capped.
    let mut truncation = truncate_head(
        &raw_output,
        TruncationOptions {
            max_lines: Some(usize::MAX),
            max_bytes: None,
        },
    );
    truncation.total_lines = results.len();
    truncation.total_bytes = raw_output.len();
    let mut output = truncation.content.clone();
    let mut details = LsToolDetails::default();
    let mut notices: Vec<String> = Vec::new();
    if entry_limit_reached {
        notices.push(format!(
            "{effective_limit} entries limit reached. Use limit={} for more",
            effective_limit.saturating_mul(2)
        ));
        details.entry_limit_reached = Some(effective_limit);
    }
    if truncation.truncated {
        notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
        details.truncation = Some(truncation);
    }
    if !notices.is_empty() {
        output.push_str(&format!("\n\n[{}]", notices.join(". ")));
    }
    (output, details)
}

/// Runs one ls call, `execute`.
pub async fn run_ls(
    arguments: &JsonValue,
    cwd: &str,
    operations: &dyn LsOperations,
    signal: Option<&dpi_ai_core::CancelToken>,
) -> Result<AgentToolResult, ToolFailure> {
    if signal.is_some_and(dpi_ai_core::CancelToken::is_cancelled) {
        return Err(ToolFailure::new("Operation aborted"));
    }
    let path = arguments
        .get("path")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty());
    let dir_path = resolve_to_cwd(path.unwrap_or("."), cwd);
    // A limit of 0 would list nothing and report "(empty directory)", so it means 1.
    let effective_limit = arguments
        .get("limit")
        .and_then(|value| match value {
            JsonValue::Number(number) => Some(number.get()),
            _ => None,
        })
        .map_or(DEFAULT_LIMIT, |value| value.floor().max(1.0) as u64);

    if !operations.exists(&dir_path) {
        return Err(ToolFailure::new(format!("Path not found: {dir_path}")));
    }
    match operations.is_directory(&dir_path) {
        Some(true) => {}
        Some(false) => {
            return Err(ToolFailure::new(format!("Not a directory: {dir_path}")));
        }
        // The original's `fsStat` throws on a directory that vanished between the two calls, and the
        // outer `catch` rethrows it, so the failure is a generic one rather than "not a directory".
        None => return Err(ToolFailure::new(format!("Path not found: {dir_path}"))),
    }
    let entries = operations
        .read_dir(&dir_path)
        .map_err(|message| ToolFailure::new(format!("Cannot read directory: {message}")))?;

    if signal.is_some_and(dpi_ai_core::CancelToken::is_cancelled) {
        return Err(ToolFailure::new("Operation aborted"));
    }

    let (results, entry_limit_reached) =
        format_entries(&dir_path, entries, effective_limit, operations);
    if results.is_empty() {
        return Ok(AgentToolResult {
            content: vec![UserContentBlock::Text(dpi_ai_core::TextContent::new(
                "(empty directory)",
            ))],
            details: None,
            ..AgentToolResult::default()
        });
    }
    let (output, details) = format_output(&results, effective_limit, entry_limit_reached);
    Ok(AgentToolResult {
        content: vec![UserContentBlock::Text(dpi_ai_core::TextContent::new(
            output,
        ))],
        details: details.to_json(),
        ..AgentToolResult::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A filesystem whose answers a test writes down.
    struct FakeFs {
        exists: bool,
        directories: Vec<String>,
        entries: Vec<String>,
        unreadable_message: Option<String>,
    }

    impl LsOperations for FakeFs {
        fn exists(&self, _absolute_path: &str) -> bool {
            self.exists
        }

        fn is_directory(&self, absolute_path: &str) -> Option<bool> {
            let listed = self
                .directories
                .iter()
                .any(|name| absolute_path == name || absolute_path == format!("/dir/{name}"));
            Some(listed || absolute_path == "/dir")
        }

        fn read_dir(&self, _absolute_path: &str) -> Result<Vec<String>, String> {
            match &self.unreadable_message {
                Some(message) => Err(message.clone()),
                None => Ok(self.entries.clone()),
            }
        }
    }

    fn entries(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn sorting_is_case_insensitive_and_alphabetical() {
        // `readdir` order first, then the stable fold: `B.txt` and `b.txt` collide and keep name order.
        let mut names = entries(&["B.txt", "a.txt", "b.txt", "c.txt"]);
        sort_entry_names(&mut names);
        assert_eq!(names, vec!["a.txt", "B.txt", "b.txt", "c.txt"]);
    }

    #[test]
    fn the_local_directory_read_is_byte_sorted() {
        let root = std::env::temp_dir().join(format!("dpi-ls-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // Created in reverse order: a filesystem that returns creation order would list `zeta` first.
        for name in ["zeta.txt", "mid.txt", "alpha.txt"] {
            std::fs::write(root.join(name), "").unwrap();
        }
        let names = LocalLsOperations
            .read_dir(&root.to_string_lossy())
            .expect("the directory is readable");
        assert_eq!(names, ["alpha.txt", "mid.txt", "zeta.txt"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_directory_gets_a_slash_and_a_file_does_not() {
        let fs = FakeFs {
            exists: true,
            directories: entries(&["src"]),
            entries: entries(&["src", "a.txt"]),
            unreadable_message: None,
        };
        let (results, reached) = format_entries("/dir", fs.entries.clone(), 500, &fs);
        assert_eq!(results, vec!["a.txt", "src/"]);
        assert!(!reached);
    }

    #[test]
    fn the_entry_limit_stops_before_the_entry_that_would_exceed_it() {
        let fs = FakeFs {
            exists: true,
            directories: Vec::new(),
            entries: entries(&["a", "b", "c"]),
            unreadable_message: None,
        };
        let (results, reached) = format_entries("/dir", fs.entries.clone(), 2, &fs);
        assert_eq!(results, vec!["a", "b"]);
        assert!(reached, "a third entry existed");
    }

    #[test]
    fn an_unreadable_entry_is_skipped_without_consuming_the_limit() {
        struct SkipsOne;
        impl LsOperations for SkipsOne {
            fn exists(&self, _absolute_path: &str) -> bool {
                true
            }
            fn is_directory(&self, absolute_path: &str) -> Option<bool> {
                (absolute_path != "/dir/dangling").then_some(false)
            }
            fn read_dir(&self, _absolute_path: &str) -> Result<Vec<String>, String> {
                Ok(entries(&["dangling", "x", "y"]))
            }
        }
        let (results, reached) =
            format_entries("/dir", entries(&["dangling", "x", "y"]), 2, &SkipsOne);
        assert_eq!(
            results,
            vec!["x", "y"],
            "the limit was not spent on the skip"
        );
        assert!(!reached);
    }

    #[test]
    fn an_empty_listing_is_reported_as_an_empty_directory() {
        let fs = FakeFs {
            exists: true,
            directories: vec!["/empty".to_owned()],
            entries: Vec::new(),
            unreadable_message: None,
        };
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("path", "/empty");
        let result = futures_lite_block_on(run_ls(&JsonValue::Object(arguments), "/", &fs, None));
        assert_eq!(
            result.expect("a result").text_content(),
            "(empty directory)"
        );
    }

    #[test]
    fn a_missing_path_is_named_in_the_error() {
        let fs = FakeFs {
            exists: false,
            directories: Vec::new(),
            entries: Vec::new(),
            unreadable_message: None,
        };
        let result = futures_lite_block_on(run_ls(&JsonValue::Null, "/nowhere", &fs, None));
        assert_eq!(
            result.expect_err("a failure").message,
            "Path not found: /nowhere"
        );
    }

    #[test]
    fn a_file_is_refused_with_not_a_directory() {
        let fs = FakeFs {
            exists: true,
            directories: Vec::new(),
            entries: Vec::new(),
            unreadable_message: None,
        };
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("path", "file.txt");
        let result =
            futures_lite_block_on(run_ls(&JsonValue::Object(arguments), "/work", &fs, None));
        assert!(
            result
                .expect_err("a failure")
                .message
                .starts_with("Not a directory:")
        );
    }

    #[test]
    fn an_unreadable_directory_names_the_operating_systems_message() {
        let fs = FakeFs {
            exists: true,
            directories: Vec::new(),
            entries: Vec::new(),
            unreadable_message: Some("Permission denied".to_owned()),
        };
        let result = futures_lite_block_on(run_ls(&JsonValue::Null, "/dir", &fs, None));
        assert_eq!(
            result.expect_err("a failure").message,
            "Cannot read directory: Permission denied"
        );
    }

    #[test]
    fn the_entry_limit_notice_suggests_doubling_the_limit() {
        let fs = FakeFs {
            exists: true,
            directories: Vec::new(),
            entries: entries(&["a", "b", "c"]),
            unreadable_message: None,
        };
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("limit", JsonValue::from(2i64));
        let result =
            futures_lite_block_on(run_ls(&JsonValue::Object(arguments), "/dir", &fs, None))
                .expect("a result");
        assert_eq!(
            result.text_content(),
            "a\nb\n\n[2 entries limit reached. Use limit=4 for more]"
        );
        let details = result.details.expect("details");
        assert_eq!(
            details.get("entryLimitReached"),
            Some(&JsonValue::from(2u64))
        );
    }

    #[test]
    fn a_limit_below_one_still_returns_one_entry() {
        let fs = FakeFs {
            exists: true,
            directories: Vec::new(),
            entries: entries(&["a", "b"]),
            unreadable_message: None,
        };
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("limit", JsonValue::from(0i64));
        let result =
            futures_lite_block_on(run_ls(&JsonValue::Object(arguments), "/dir", &fs, None))
                .expect("a result");
        assert!(
            result.text_content().starts_with("a\n\n[1 entries limit"),
            "got {:?}",
            result.text_content()
        );
    }

    #[test]
    fn a_pre_cancelled_call_does_nothing() {
        let fs = FakeFs {
            exists: true,
            directories: Vec::new(),
            entries: entries(&["a"]),
            unreadable_message: None,
        };
        let signal = dpi_ai_core::CancelToken::new();
        signal.cancel();
        let result = futures_lite_block_on(run_ls(&JsonValue::Null, "/dir", &fs, Some(&signal)));
        assert_eq!(result.expect_err("a failure").message, "Operation aborted");
    }

    #[test]
    fn the_schema_requires_nothing() {
        // TypeBox omits `required` entirely when no member is required, so an absent key and an empty
        // list mean the same thing; the port writes what TypeBox writes.
        let json = crate::typebox::to_json_schema(&ls_schema());
        let object = json.as_object().expect("an object schema");
        let required = object
            .get("required")
            .and_then(JsonValue::as_array)
            .map_or(0, <[JsonValue]>::len);
        assert_eq!(required, 0);
        let properties = object
            .get("properties")
            .and_then(JsonValue::as_object)
            .expect("properties");
        assert_eq!(properties.len(), 2);
    }

    /// A minimal block-on, so a test need not depend on a particular runtime's macro.
    fn futures_lite_block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(future)
    }
}
