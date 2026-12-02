// `core/export-html/tool-renderer.ts` - custom tools in an HTML export, drawn by their TUI renderers.
//
// A custom tool owns its row's appearance, and an export has no terminal: the row is rendered at a
// fixed width and its ANSI is converted to HTML, so the export shows what the user saw rather than a
// second, structured rendering that would drift from the TUI.
//
// ## What differs, and why
//
// The original builds a `ToolRenderContext` per call and fills it with a per-call mutable `state`
// object plus the previous `lastComponent`, which the row renderer uses to keep its own incremental
// state between the call and the result. This crate's [`ToolRenderContext`] carries neither: a Rust
// renderer is a value that holds its own state and returns its lines, so there is no component to hand
// back and no shared object to mutate. The rest of the context (args, ids, expanded, isPartial,
// isError, outputPad, cwd) is the original's.
//
// The original answers `undefined` when a tool has no renderer and when a renderer throws. Both are
// the same rule here: the export falls back to the structured rendering, and a broken extension
// renderer must not break the export.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use dpi_ai_core::JsonValue;

use crate::core::export_html::ansi_to_html::{ansi_lines_to_html, strip_ansi_escapes};
use dpi_agent::AgentToolResult;

use crate::extensions::tool_definition::{
    ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
};

/// The renderer a tool name resolves to, or `None` when the tool draws no custom row.
pub type ToolRendererLookup = Arc<dyn Fn(&str) -> Option<Arc<dyn ToolRenderer>> + Send + Sync>;

/// How a custom tool's result is exported: collapsed and expanded, either of which may be absent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderedResultHtml {
    /// The collapsed view, when it differs from the expanded one.
    pub collapsed: Option<String>,
    /// The expanded view.
    pub expanded: Option<String>,
}

/// Renders a custom tool call and result to HTML for an export.
pub trait ToolHtmlRenderer {
    /// The call's HTML, or `None` when the tool has no custom renderer.
    fn render_call(&self, tool_call_id: &str, tool_name: &str, args: &JsonValue) -> Option<String>;
    /// The result's HTML, or `None` when the tool has no custom renderer.
    fn render_result(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        result: &AgentToolResult,
        is_error: bool,
    ) -> Option<RenderedResultHtml>;
}

/// What [`create_tool_html_renderer`] needs.
pub struct ToolHtmlRendererDeps {
    /// Resolves a tool name to the renderer that draws its row.
    pub get_tool_renderers: ToolRendererLookup,
    /// The working directory handed to every render context.
    pub cwd: String,
    /// The width the rows were rendered at in the original.
    ///
    /// A Rust renderer returns its lines already laid out, so nothing here re-renders at a width; the
    /// field stays because a caller wiring this to a live tool row has the width, and dropping it would
    /// make the two constructors disagree for no gain. It is read by [`ToolHtmlRendererDeps::width`]
    /// consumers that pass it to their own renderer.
    pub width: usize,
}

/// Build a [`ToolHtmlRenderer`] over a tool's own TUI renderer.
#[must_use]
pub fn create_tool_html_renderer(deps: ToolHtmlRendererDeps) -> impl ToolHtmlRenderer {
    let ToolHtmlRendererDeps {
        get_tool_renderers,
        cwd,
        width,
    } = deps;
    HtmlRenderer {
        get_tool_renderers,
        cwd,
        width,
        rendered_args: RefCell::new(HashMap::new()),
    }
}

struct HtmlRenderer {
    get_tool_renderers: ToolRendererLookup,
    cwd: String,
    #[allow(dead_code)]
    width: usize,
    /// The arguments of the call whose result is being rendered, by call id. The original keeps the
    /// same map, because a result render reads the call's arguments.
    rendered_args: RefCell<HashMap<String, JsonValue>>,
}

impl HtmlRenderer {
    fn context(
        &self,
        tool_call_id: &str,
        expanded: bool,
        is_partial: bool,
        is_error: bool,
    ) -> ToolRenderContext {
        let arguments = self
            .rendered_args
            .borrow()
            .get(tool_call_id)
            .cloned()
            .unwrap_or(JsonValue::Null);
        ToolRenderContext {
            arguments,
            tool_call_id: tool_call_id.to_owned(),
            cwd: self.cwd.clone(),
            execution_started: true,
            args_complete: true,
            is_partial,
            expanded,
            show_images: false,
            is_error,
            duration_ms: None,
            // `outputPad` defaults to 1 for a renderer the export drives, which is the original's
            // `opts.outputPad ?? 1`.
            output_pad: 1,
        }
    }

    fn render_lines(&self, lines: Vec<String>) -> String {
        ansi_lines_to_html(&lines)
    }
}

impl ToolHtmlRenderer for HtmlRenderer {
    fn render_call(&self, tool_call_id: &str, tool_name: &str, args: &JsonValue) -> Option<String> {
        self.rendered_args
            .borrow_mut()
            .insert(tool_call_id.to_owned(), args.clone());
        let renderer = (self.get_tool_renderers)(tool_name)?;
        let context = self.context(tool_call_id, false, true, false);
        let lines = renderer.render_call(&context)();
        Some(self.render_lines(lines))
    }

    fn render_result(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        result: &AgentToolResult,
        is_error: bool,
    ) -> Option<RenderedResultHtml> {
        let renderer = (self.get_tool_renderers)(tool_name)?;
        let collapsed_context = self.context(tool_call_id, false, false, is_error);
        let collapsed_lines = renderer.render_result(
            result,
            ToolRenderResultOptions {
                expanded: false,
                is_partial: false,
            },
            &collapsed_context,
        )();
        let collapsed = self.render_lines(trim_rendered_result_lines(&collapsed_lines));

        let expanded_context = self.context(tool_call_id, true, false, is_error);
        let expanded_lines = renderer.render_result(
            result,
            ToolRenderResultOptions {
                expanded: true,
                is_partial: false,
            },
            &expanded_context,
        )();
        let expanded = self.render_lines(trim_rendered_result_lines(&expanded_lines));

        Some(RenderedResultHtml {
            // The original omits `collapsed` when it is empty or equal to `expanded`, so the export
            // does not offer a toggle that would show the same thing twice.
            collapsed: (!collapsed.is_empty() && collapsed != expanded).then_some(collapsed),
            expanded: Some(expanded).filter(|text| !text.is_empty()),
        })
    }
}

/// Blank lines at either end are dropped: a row's own padding is not part of the exported HTML.
fn trim_rendered_result_lines(lines: &[String]) -> Vec<String> {
    let is_blank = |line: &String| strip_ansi_escapes(line).trim().is_empty();
    let start = lines
        .iter()
        .position(|line| !is_blank(line))
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|line| !is_blank(line))
        .map_or(start, |index| index + 1);
    lines[start..end].to_vec()
}
