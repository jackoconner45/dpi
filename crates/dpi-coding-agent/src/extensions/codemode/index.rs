// The `codemode` tool as an extension, ported from `extensions/codemode/index.ts`.
//
// The CLI loads it as a built-in extension; SDK users add `createCodemodeExtension()` to their
// extension factories. It is registered *inactive*: activating it is a decision (`--tools`, the
// `defaultTools` setting, or `setActiveTools()`), and the MCP extension activates it when MCP tools are
// reachable only from scripts.
//
// ## What the three settings reads do
//
//   * `mode` (`codemode.mode`) is the loadout policy: `on` annotates direct tools with how a script
//     calls them, `only` moves every callable tool into the codemode description. Anything the setting
//     does not spell `only` reads as the default, which is the original's
//     `=== "only" ? "only" : SETTINGS_DEFAULTS.codemode.mode`.
//   * `inlineBudget` (`codemode.inlineBudget`) is how many estimated tokens the tool sections may use.
//     A value that is not a finite number at least 0 is *absent*, not zero: an invalid setting lists
//     every tool rather than none.
//   * `models` exposes the model catalog to scripts. It defaults to *on*, and an explicit option
//     overrides the setting only when the caller supplied one.
//
// ## Shape
//
// The original's factory closure receives `dpi` and pulls four answers out of it. Here the caller
// supplies those answers as an [`ExtensionActions`] (the port's `dpi`) plus the two facts a library
// cannot read for itself: the `docs` path a description points scripts at, and the settings document.

use std::collections::BTreeMap;
use std::sync::Arc;

use dpi_ai_core::JsonValue;

use crate::core::extensions::types::ExtensionActions;
use crate::core::tools::tool_definition_wrapper::ExecutableTool;
use crate::extensions::codemode::tool::{
    CodemodeMode, CodemodeModelRuntime, CodemodeStoreEntryData, CodemodeToolOptions,
    create_codemode_tool_definition,
};
use crate::extensions::tool_definition::ToolNamespace;
use crate::settings_defaults::SETTINGS_DEFAULTS;

/// What `create_codemode_extension` is told beyond the session.
#[derive(Clone, Debug, Default)]
pub struct CodemodeExtensionOptions {
    /// Overrides the `codemode.mode` setting.
    pub mode: Option<CodemodeMode>,
    /// Overrides the `codemode.inlineBudget` setting.
    pub inline_budget: Option<f64>,
    /// Expose the model catalog and classifiers to scripts as `models`. Default: on.
    pub models: Option<bool>,
    /// The session's model registry, which the `models` namespace answers from.
    ///
    /// The original reads `ctx.modelRegistry` at call time; a Rust extension has no such context, so
    /// the host that builds the extension supplies the registry its session uses. Without it, `models`
    /// is declared but no global is registered.
    pub model_runtime: Option<CodemodeModelRuntime>,
}

/// The mode the session's settings state, `readMode`.
#[must_use]
pub fn read_mode(settings: &crate::settings_manager::Settings) -> CodemodeMode {
    if settings
        .get("codemode")
        .and_then(|codemode| codemode.get("mode"))
        .and_then(serde_json::Value::as_str)
        == Some("only")
    {
        return CodemodeMode::Only;
    }
    CodemodeMode::read(Some(SETTINGS_DEFAULTS.codemode.mode))
}

/// The inline budget the session's settings state, `readInlineBudget`.
///
/// `None` means "list every tool": a non-numeric, non-finite or negative setting is absent rather than
/// zero.
#[must_use]
pub fn read_inline_budget(settings: &crate::settings_manager::Settings) -> Option<f64> {
    let budget = settings
        .get("codemode")
        .and_then(|codemode| codemode.get("inlineBudget"))
        .and_then(serde_json::Value::as_f64)?;
    (budget.is_finite() && budget >= 0.0).then_some(budget)
}

/// The `codemode` extension, `createCodemodeExtension`.
///
/// `docs_path` is where the description's model-facing lines point a script's author; the crate
/// resolves a package asset through `config::get_docs_path`, so it is the caller's.
#[must_use]
pub fn create_codemode_extension(
    options: &CodemodeExtensionOptions,
    actions: Arc<dyn ExtensionActions>,
    docs_path: &str,
) -> ExecutableTool {
    let tool_options = CodemodeToolOptions {
        append_entry: Some(Arc::new({
            let actions = Arc::clone(&actions);
            move |custom_type: &str, data: CodemodeStoreEntryData| {
                let mut object = dpi_ai_core::JsonObject::default();
                object.insert("set", JsonValue::Object(data.set));
                object.insert(
                    "delete",
                    JsonValue::Array(
                        data.delete
                            .into_iter()
                            .map(JsonValue::String)
                            .collect::<Vec<_>>(),
                    ),
                );
                actions.append_entry(custom_type, Some(JsonValue::Object(object)));
            }
        })),
        get_tool_namespace: Some(Arc::new({
            let actions = Arc::clone(&actions);
            move |name: &str| {
                actions
                    .get_all_tools()
                    .into_iter()
                    .find(|tool| tool.name == name)
                    .and_then(|tool| tool.namespace)
                    .map(|namespace| ToolNamespace {
                        name: namespace,
                        ..ToolNamespace::default()
                    })
            }
        })),
        get_tool_guidelines: Some(Arc::new({
            let actions = Arc::clone(&actions);
            move || -> BTreeMap<String, Vec<String>> {
                actions
                    .get_all_tools()
                    .into_iter()
                    .map(|tool| (tool.name, tool.prompt_guidelines))
                    .collect()
            }
        })),
        get_mode: Some(Arc::new({
            let actions = Arc::clone(&actions);
            let mode = options.mode;
            move || mode.unwrap_or_else(|| read_mode(&actions.get_settings()))
        })),
        get_inline_budget: Some(Arc::new({
            let actions = Arc::clone(&actions);
            let budget = options.inline_budget;
            move || {
                Some(budget.unwrap_or_else(|| {
                    read_inline_budget(&actions.get_settings())
                        .unwrap_or(SETTINGS_DEFAULTS.codemode.inline_budget as f64)
                }))
            }
        })),
        models: options.models.unwrap_or(true),
        model_runtime: options.model_runtime.clone(),
        docs_path: Some(docs_path.to_owned()),
        ..CodemodeToolOptions::default()
    };
    let mut tool = create_codemode_tool_definition(tool_options, docs_path);
    // The original's `dpi.registerTool({ ...createCodemodeToolDefinition(...), defaultActive: false })`:
    // the definition states no default, and the registration is what keeps codemode inactive until
    // `--tools`, `defaultTools` or `setActiveTools()` activates it.
    tool.definition.default_active = Some(false);
    tool
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(document: serde_json::Value) -> crate::settings_manager::Settings {
        document
    }

    #[test]
    fn a_mode_that_is_not_only_reads_as_the_default() {
        assert_eq!(
            read_mode(&settings(serde_json::json!({}))),
            CodemodeMode::On
        );
        assert_eq!(
            read_mode(&settings(serde_json::json!({"codemode": {"mode": "on"}}))),
            CodemodeMode::On
        );
        assert_eq!(
            read_mode(&settings(serde_json::json!({"codemode": {"mode": "only"}}))),
            CodemodeMode::Only
        );
        assert_eq!(
            read_mode(&settings(serde_json::json!({"codemode": {"mode": 7}}))),
            CodemodeMode::On
        );
    }

    #[test]
    fn an_invalid_budget_is_absent_rather_than_zero() {
        assert_eq!(read_inline_budget(&settings(serde_json::json!({}))), None);
        assert_eq!(
            read_inline_budget(&settings(
                serde_json::json!({"codemode": {"inlineBudget": -1}})
            )),
            None
        );
        assert_eq!(
            read_inline_budget(&settings(
                serde_json::json!({"codemode": {"inlineBudget": "3000"}})
            )),
            None
        );
        assert_eq!(
            read_inline_budget(&settings(
                serde_json::json!({"codemode": {"inlineBudget": 0}})
            )),
            Some(0.0)
        );
        assert_eq!(
            read_inline_budget(&settings(
                serde_json::json!({"codemode": {"inlineBudget": 2500}})
            )),
            Some(2500.0)
        );
    }
}
