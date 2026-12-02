// Tool call and result rendering component, ported from
// `modes/interactive/components/tool-execution.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use dpi_ai_core::JsonValue;
use dpi_ai_core::content::UserContentBlock;
use dpi_tui::component::{
    Component, MouseButton, MouseEvent, MouseEventType, MouseResult, SharedComponent,
};
use dpi_tui::components::basic::{Box as TuiBox, Container, Spacer, Styler, Text};
use dpi_tui::components::image::{Image, ImageOptions, ImageTheme};
use dpi_tui::components::mouse_region::MouseRegion;
use dpi_tui::render_handle::RenderHandle;
use dpi_tui::terminal_image::detect_capabilities_from_process;

use crate::core::tools::render_utils::{format_tool_call_with_args, get_text_output};
use crate::core::tools::renderers::index::create_all_tool_renderers;
use crate::extensions::tool_definition::{
    RenderShell, ToolDefinition, ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
};
use crate::modes::interactive::components::keybinding_hints::key_hint_active;
use crate::modes::interactive::theme::theme::current_theme;

const FALLBACK_PREVIEW_LINES: usize = 10;

/// Options configuring [`ToolExecutionComponent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolExecutionOptions {
    /// Whether image blocks are rendered inline when the terminal supports graphics.
    pub show_images: bool,
    /// Target width in terminal cells for inline images.
    pub image_width_cells: usize,
    /// Horizontal padding for tool call/result boxes.
    pub output_pad: usize,
}

impl Default for ToolExecutionOptions {
    fn default() -> Self {
        Self {
            show_images: true,
            image_width_cells: 60,
            output_pad: 1,
        }
    }
}

/// Renderer configuration supplied for a tool row.
#[derive(Clone)]
pub struct ToolRendererEntry {
    /// Framing mode (`Default` uses the standard colored box; `SelfRendered` owns its framing).
    pub render_shell: RenderShell,
    /// Call and result line renderer.
    pub renderer: Arc<dyn ToolRenderer>,
}

impl ToolRendererEntry {
    /// Looks up a built-in renderer entry by tool name (`read`, `bash`, `powershell`, `edit`, `write`, `grep`, `find`, `ls`).
    #[must_use]
    pub fn builtin(tool_name: &str) -> Option<Self> {
        create_all_tool_renderers()
            .into_iter()
            .find(|(name, _)| *name == tool_name)
            .map(|(_, renderer)| Self {
                render_shell: RenderShell::Default,
                renderer,
            })
    }

    /// Extracts a renderer entry from a [`ToolDefinition`], if it defines one.
    #[must_use]
    pub fn from_definition(def: &ToolDefinition) -> Option<Self> {
        def.renderer.as_ref().map(|renderer| Self {
            render_shell: def.render_shell,
            renderer: Arc::clone(renderer),
        })
    }
}

/// Result payload handed to [`ToolExecutionComponent::update_result`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolExecutionResult {
    /// Output blocks (text and/or images).
    pub content: Vec<UserContentBlock>,
    /// Optional structured tool details.
    pub details: Option<JsonValue>,
    /// Whether the tool returned an error.
    pub is_error: bool,
    /// Final execution duration in milliseconds.
    pub duration_ms: Option<f64>,
}

#[derive(Clone, PartialEq, Eq)]
struct ImageSource {
    data: String,
    mime_type: String,
    width_cells: usize,
}

struct FnLinesComponent {
    lines_fn: Box<dyn Fn() -> Vec<String> + Send + Sync>,
}

impl Component for FnLinesComponent {
    fn render(&self, _width: usize) -> Vec<String> {
        let lines = (self.lines_fn)();
        // The original's renderers hand back a `Text`, and `Text.render` draws nothing for an empty
        // or whitespace-only string. A collapsed `read` result is exactly that: its renderer returns
        // `imageWarning`, which is `""` unless the model refused the image. A line list has to make
        // the same choice, or the row gains a blank line the original does not draw.
        if lines.len() == 1 && lines[0].trim().is_empty() {
            return Vec::new();
        }
        lines
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

struct ToolExecutionInner {
    root: Rc<RefCell<Container>>,
    content_box: Rc<RefCell<TuiBox>>,
    content_text: Rc<RefCell<Text>>,
    self_render_container: Rc<RefCell<Container>>,
    self_render_height: usize,
    image_components: Vec<Rc<RefCell<Image>>>,
    image_sources: Vec<ImageSource>,
    image_spacers: Vec<Rc<RefCell<Spacer>>>,
    tool_name: String,
    tool_call_id: String,
    args: JsonValue,
    expanded: bool,
    show_images: bool,
    image_width_cells: usize,
    output_pad: usize,
    is_partial: bool,
    tool_renderer: Option<ToolRendererEntry>,
    render_handle: Option<RenderHandle>,
    cwd: String,
    execution_started: bool,
    args_complete: bool,
    args_pending: bool,
    result: Option<ToolExecutionResult>,
    hide_component: bool,
}

/// Renders a single tool invocation, streaming args/results, and inline images.
pub struct ToolExecutionComponent {
    inner: Rc<RefCell<ToolExecutionInner>>,
}

impl ToolExecutionComponent {
    /// Creates a new tool execution display row.
    #[must_use]
    pub fn new(
        tool_name: impl Into<String>,
        tool_call_id: impl Into<String>,
        args: JsonValue,
        options: ToolExecutionOptions,
        tool_renderer: Option<ToolRendererEntry>,
        render_handle: Option<RenderHandle>,
        cwd: impl Into<String>,
    ) -> Self {
        let content_box = Rc::new(RefCell::new(TuiBox::new(
            1,
            1,
            Some(make_bg_styler("toolPendingBg")),
        )));
        let content_text = Rc::new(RefCell::new(Text::new(
            "",
            1,
            1,
            Some(make_bg_styler("toolPendingBg")),
        )));
        let self_render_container = Rc::new(RefCell::new(Container::new()));

        let inner = Rc::new(RefCell::new(ToolExecutionInner {
            root: Rc::new(RefCell::new(Container::new())),
            content_box: Rc::clone(&content_box),
            content_text: Rc::clone(&content_text),
            self_render_container: Rc::clone(&self_render_container),
            self_render_height: 0,
            image_components: Vec::new(),
            image_sources: Vec::new(),
            image_spacers: Vec::new(),
            tool_name: tool_name.into(),
            tool_call_id: tool_call_id.into(),
            args,
            expanded: false,
            show_images: options.show_images,
            image_width_cells: options.image_width_cells.max(1),
            output_pad: options.output_pad,
            is_partial: true,
            tool_renderer,
            render_handle,
            cwd: cwd.into(),
            execution_started: false,
            args_complete: false,
            args_pending: false,
            result: None,
            hide_component: false,
        }));

        {
            let root_rc = Rc::clone(&inner.borrow().root);
            let renderer_shell = inner
                .borrow()
                .tool_renderer
                .as_ref()
                .map(|e| e.render_shell);
            let mut root = root_rc.borrow_mut();
            root.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            match renderer_shell {
                Some(RenderShell::SelfRendered) => {
                    root.add_child(Rc::clone(&self_render_container) as SharedComponent);
                }
                Some(RenderShell::Default) => {
                    root.add_child(Rc::clone(&content_box) as SharedComponent);
                }
                None => {
                    let region =
                        wrap_result_region(&inner, Rc::clone(&content_text) as SharedComponent);
                    root.add_child(region);
                }
            }
        }

        update_display(&inner);
        Self { inner }
    }

    /// Updates streamed arguments, deferred until the next render frame.
    pub fn update_args(&mut self, args: JsonValue) {
        {
            let mut inner = self.inner.borrow_mut();
            inner.args = args;
            inner.args_pending = true;
            if let Some(handle) = &inner.render_handle {
                handle.request_render();
            }
        }
    }

    /// Marks tool execution as having begun.
    pub fn mark_execution_started(&mut self) {
        self.inner.borrow_mut().execution_started = true;
        update_display(&self.inner);
        if let Some(handle) = &self.inner.borrow().render_handle {
            handle.request_render();
        }
    }

    /// Marks tool call argument streaming as complete.
    pub fn set_args_complete(&mut self) {
        self.inner.borrow_mut().args_complete = true;
        update_display(&self.inner);
        if let Some(handle) = &self.inner.borrow().render_handle {
            handle.request_render();
        }
    }

    /// Applies a partial or final tool execution result.
    pub fn update_result(&mut self, result: ToolExecutionResult, is_partial: bool) {
        {
            let mut inner = self.inner.borrow_mut();
            inner.result = Some(result);
            inner.is_partial = is_partial;
        }
        update_display(&self.inner);
    }

    /// Expands or collapses tool output details.
    pub fn set_expanded(&mut self, expanded: bool) {
        self.inner.borrow_mut().expanded = expanded;
        update_display(&self.inner);
    }

    /// Returns whether this row is currently expanded.
    #[must_use]
    pub fn is_expanded(&self) -> bool {
        self.inner.borrow().expanded
    }

    /// Sets horizontal padding for rendered output blocks.
    pub fn set_output_pad(&mut self, output_pad: usize) {
        self.inner.borrow_mut().output_pad = output_pad;
        update_display(&self.inner);
    }

    /// Sets whether inline images should be rendered.
    pub fn set_show_images(&mut self, show: bool) {
        self.inner.borrow_mut().show_images = show;
        update_display(&self.inner);
    }

    /// Sets the target width in terminal cells for inline images.
    pub fn set_image_width_cells(&mut self, width: usize) {
        self.inner.borrow_mut().image_width_cells = width.max(1);
        update_display(&self.inner);
    }
}

fn make_bg_styler(token: &'static str) -> Styler {
    Rc::new(move |text: &str| current_theme().bg(token, text))
}

fn wrap_result_region(
    inner: &Rc<RefCell<ToolExecutionInner>>,
    component: SharedComponent,
) -> SharedComponent {
    let weak = Rc::downgrade(inner);
    let region = MouseRegion::new(
        component,
        Box::new(move |event: MouseEvent| {
            let strong = weak.upgrade()?;
            let has_result = strong.borrow().result.is_some();
            if !has_result
                || event.kind != MouseEventType::Click
                || event.button != MouseButton::Left
            {
                return None;
            }
            let next_expanded = !strong.borrow().expanded;
            {
                let mut state = strong.borrow_mut();
                state.expanded = next_expanded;
                state.args_pending = true;
            }
            if let Some(handle) = &strong.borrow().render_handle {
                handle.request_render();
            }
            Some(MouseResult::handled())
        }),
    );
    Rc::new(RefCell::new(region))
}

fn build_render_context(inner: &ToolExecutionInner) -> ToolRenderContext {
    ToolRenderContext {
        arguments: inner.args.clone(),
        tool_call_id: inner.tool_call_id.clone(),
        cwd: inner.cwd.clone(),
        execution_started: inner.execution_started,
        args_complete: inner.args_complete,
        is_partial: inner.is_partial,
        expanded: inner.expanded,
        show_images: inner.show_images,
        is_error: inner.result.as_ref().is_some_and(|r| r.is_error),
        duration_ms: if inner.is_partial {
            None
        } else {
            inner.result.as_ref().and_then(|r| r.duration_ms)
        },
        output_pad: inner.output_pad,
    }
}

fn text_output_for(inner: &ToolExecutionInner) -> String {
    let Some(result) = &inner.result else {
        return String::new();
    };
    let caps = detect_capabilities_from_process();
    get_text_output(&result.content, inner.show_images, &caps)
}

fn create_call_fallback(inner: &ToolExecutionInner) -> SharedComponent {
    let theme = current_theme();
    let static_theme = crate::modes::interactive::theme::theme::default_theme();
    let _ = theme;
    let formatted = format_tool_call_with_args(
        &inner.tool_name,
        Some(&inner.args),
        static_theme,
        inner.expanded,
    );
    Rc::new(RefCell::new(Text::new(formatted, 0, 0, None)))
}

fn result_fallback_text(inner: &ToolExecutionInner) -> Option<String> {
    let output = text_output_for(inner);
    if output.is_empty() {
        return None;
    }
    let theme = current_theme();
    let lines: Vec<&str> = output.split('\n').collect();
    let limit = if inner.expanded {
        lines.len()
    } else {
        FALLBACK_PREVIEW_LINES.min(lines.len())
    };
    let remaining = lines.len().saturating_sub(limit);
    let mut text = lines[..limit]
        .iter()
        .map(|line| theme.fg("toolOutput", line))
        .collect::<Vec<_>>()
        .join("\n");
    if remaining > 0 {
        text.push_str(&format!(
            "{} {}{}",
            theme.fg("muted", &format!("\n... ({remaining} more lines,")),
            key_hint_active("app.tools.expand", "to expand"),
            theme.fg("muted", ")"),
        ));
    }
    Some(text)
}

fn create_result_fallback(inner: &ToolExecutionInner) -> Option<SharedComponent> {
    result_fallback_text(inner)
        .map(|text| Rc::new(RefCell::new(Text::new(text, 0, 0, None))) as SharedComponent)
}

fn update_display(inner_rc: &Rc<RefCell<ToolExecutionInner>>) {
    let mut inner = inner_rc.borrow_mut();
    inner.args_pending = false;

    let bg_token = if inner.is_partial {
        "toolPendingBg"
    } else if inner.result.as_ref().is_some_and(|r| r.is_error) {
        "toolErrorBg"
    } else {
        "toolSuccessBg"
    };
    let bg_styler = make_bg_styler(bg_token);

    let has_content;
    inner.hide_component = false;

    if let Some(entry) = inner.tool_renderer.clone() {
        let context = build_render_context(&inner);
        let call_component: SharedComponent = {
            let lines_fn = entry.renderer.render_call(&context);
            Rc::new(RefCell::new(FnLinesComponent { lines_fn }))
        };
        let call_region = wrap_result_region(inner_rc, call_component);

        let result_component: Option<SharedComponent> = if let Some(result) = &inner.result {
            let agent_result = dpi_agent::AgentToolResult {
                content: result.content.clone(),
                details: result.details.clone(),
                structured_content: None,
                usage: None,
                is_error: Some(result.is_error),
                terminate: None,
            };
            let lines_fn = entry.renderer.render_result(
                &agent_result,
                ToolRenderResultOptions {
                    expanded: inner.expanded,
                    is_partial: inner.is_partial,
                },
                &context,
            );
            let comp: SharedComponent = Rc::new(RefCell::new(FnLinesComponent { lines_fn }));
            Some(wrap_result_region(inner_rc, comp))
        } else {
            None
        };

        // Also keep fallback available if a custom renderer returns empty lines at mount
        let _ = create_call_fallback(&inner);
        let _ = create_result_fallback(&inner);

        match entry.render_shell {
            RenderShell::SelfRendered => {
                let mut container = inner.self_render_container.borrow_mut();
                container.clear();
                container.add_child(call_region);
                has_content = true;
                if let Some(res) = result_component {
                    container.add_child(res);
                }
            }
            RenderShell::Default => {
                let mut box_ref = inner.content_box.borrow_mut();
                box_ref.set_bg(Some(bg_styler));
                box_ref.set_padding_x(inner.output_pad);
                box_ref.clear();
                box_ref.add_child(call_region);
                has_content = true;
                if let Some(res) = result_component {
                    box_ref.add_child(res);
                }
            }
        }
    } else {
        // A tool with no renderer of its own (`web_search` from an extension, for example) still gets
        // the original's default row: `formatToolCallWithArgs` - the title and `key=value` pairs on
        // one line - then the result's text. Printing the tool name, a blank line and the raw
        // argument JSON was a different row entirely, and only showed up for tools outside the
        // built-in renderer table.
        let static_theme = crate::modes::interactive::theme::theme::default_theme();
        let call = format_tool_call_with_args(
            &inner.tool_name,
            Some(&inner.args),
            static_theme,
            inner.expanded,
        );
        let formatted = match result_fallback_text(&inner) {
            Some(result) => format!("{call}\n{result}"),
            None => call,
        };
        let mut text_ref = inner.content_text.borrow_mut();
        text_ref.set_custom_bg(Some(bg_styler));
        text_ref.set_padding_x(inner.output_pad);
        text_ref.set_text(formatted);
        has_content = true;
    }

    let previous_images = std::mem::take(&mut inner.image_components);
    let previous_sources = std::mem::take(&mut inner.image_sources);
    let previous_spacers = std::mem::take(&mut inner.image_spacers);

    let root_rc = Rc::clone(&inner.root);
    for img in &previous_images {
        let shared = Rc::clone(img) as SharedComponent;
        root_rc.borrow_mut().remove_child(&shared);
    }
    for spacer in &previous_spacers {
        let shared = Rc::clone(spacer) as SharedComponent;
        root_rc.borrow_mut().remove_child(&shared);
    }

    if let Some(result) = inner.result.clone() {
        let caps = detect_capabilities_from_process();
        if caps.images.is_some() && inner.show_images {
            for block in &result.content {
                let UserContentBlock::Image(img) = block else {
                    continue;
                };
                if img.data.is_empty() || img.mime_type.is_empty() {
                    continue;
                }
                let spacer = Rc::new(RefCell::new(Spacer::new(1)));
                root_rc
                    .borrow_mut()
                    .add_child(Rc::clone(&spacer) as SharedComponent);
                inner.image_spacers.push(spacer);

                let source = ImageSource {
                    data: img.data.clone(),
                    mime_type: img.mime_type.clone(),
                    width_cells: inner.image_width_cells,
                };
                let index = inner.image_components.len();
                let image_component = if previous_sources.get(index) == Some(&source) {
                    Rc::clone(&previous_images[index])
                } else {
                    Rc::new(RefCell::new(Image::new(
                        source.data.clone(),
                        source.mime_type.clone(),
                        ImageTheme {
                            fallback_color: Rc::new(|s: &str| current_theme().fg("toolOutput", s)),
                        },
                        ImageOptions {
                            max_width_cells: Some(source.width_cells),
                            ..ImageOptions::default()
                        },
                        None,
                    )))
                };
                root_rc
                    .borrow_mut()
                    .add_child(Rc::clone(&image_component) as SharedComponent);
                inner.image_components.push(image_component);
                inner.image_sources.push(source);
            }
        }
    }

    if inner.tool_renderer.is_some() && !has_content && inner.image_components.is_empty() {
        inner.hide_component = true;
    }
}

impl Component for ToolExecutionComponent {
    fn render(&self, width: usize) -> Vec<String> {
        if self.inner.borrow().args_pending {
            update_display(&self.inner);
        }
        let inner = self.inner.borrow();
        if inner.hide_component {
            return Vec::new();
        }
        if matches!(
            inner.tool_renderer.as_ref().map(|entry| entry.render_shell),
            Some(RenderShell::SelfRendered)
        ) {
            drop(inner);
            let content_lines = self
                .inner
                .borrow()
                .self_render_container
                .borrow()
                .render(width);
            self.inner.borrow_mut().self_render_height = content_lines.len();
            let inner = self.inner.borrow();
            if content_lines.is_empty() && inner.image_components.is_empty() {
                return Vec::new();
            }
            let mut lines = Vec::new();
            if !content_lines.is_empty() {
                lines.push(String::new());
                lines.extend(content_lines);
            }
            for (spacer, image) in inner
                .image_spacers
                .iter()
                .zip(inner.image_components.iter())
            {
                lines.extend(spacer.borrow().render(width));
                lines.extend(image.borrow().render(width));
            }
            return lines;
        }
        let root = Rc::clone(&inner.root);
        drop(inner);
        root.borrow().render(width)
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        let is_self_rendered = matches!(
            self.inner
                .borrow()
                .tool_renderer
                .as_ref()
                .map(|entry| entry.render_shell),
            Some(RenderShell::SelfRendered)
        );
        let result = if !is_self_rendered {
            let root = Rc::clone(&self.inner.borrow().root);
            root.borrow_mut().handle_mouse(event)
        } else {
            let (self_height, self_container) = {
                let inner = self.inner.borrow();
                (
                    inner.self_render_height,
                    Rc::clone(&inner.self_render_container),
                )
            };
            if event.y <= 0 || event.y as usize > self_height {
                return MouseResult::ignored();
            }
            let translated = event.retarget(event.x, event.y - 1, event.width, self_height);
            self_container.borrow_mut().handle_mouse(translated)
        };
        if self.inner.borrow().args_pending {
            update_display(&self.inner);
        }
        result
    }

    fn invalidate(&mut self) {
        let root = Rc::clone(&self.inner.borrow().root);
        root.borrow_mut().invalidate();
        update_display(&self.inner);
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::content::TextContent;

    #[test]
    fn fallback_tool_renders_name_args_and_output() {
        let mut component = ToolExecutionComponent::new(
            "custom_tool",
            "call_1",
            JsonValue::parse(r#"{"path":"src/lib.rs"}"#).expect("valid json"),
            ToolExecutionOptions::default(),
            None,
            None,
            "/tmp",
        );
        component.update_result(
            ToolExecutionResult {
                content: vec![UserContentBlock::Text(TextContent::new("line1\nline2"))],
                ..ToolExecutionResult::default()
            },
            false,
        );
        let rendered = component.render(80).join("\n");
        assert!(rendered.contains("custom_tool"));
        assert!(rendered.contains("src/lib.rs"));
        assert!(rendered.contains("line1"));
        // The original's default row is `formatToolCallWithArgs`: the title and `key=value` pairs on
        // one line, then the output. Printing the name, a blank line and the raw argument JSON is a
        // different row - and one no built-in renderer test would catch, because every built-in has
        // a renderer.
        let header = rendered
            .lines()
            .find(|line| line.contains("custom_tool"))
            .expect("a header line");
        assert!(
            header.contains("path=\"src/lib.rs\""),
            "the arguments belong on the header line: {header:?}"
        );
        assert!(
            !rendered.contains("{\"path\":\"src/lib.rs\"}"),
            "the raw argument JSON must not be printed as its own block: {rendered:?}"
        );
    }

    #[test]
    fn builtin_renderer_renders_and_toggles_expansion_on_left_click() {
        let entry = ToolRendererEntry::builtin("read").expect("builtin read renderer");
        let mut component = ToolExecutionComponent::new(
            "read",
            "call_2",
            JsonValue::parse(r#"{"path":"README.md"}"#).expect("valid json"),
            ToolExecutionOptions::default(),
            Some(entry),
            None,
            "/tmp",
        );
        component.update_result(
            ToolExecutionResult {
                content: vec![UserContentBlock::Text(TextContent::new("hello\nworld"))],
                ..ToolExecutionResult::default()
            },
            false,
        );
        assert!(!component.is_expanded());
        let rendered = component.render(80);
        let event = MouseEvent::new(MouseEventType::Click, MouseButton::Left, 2, 2).retarget(
            2,
            2,
            80,
            rendered.len(),
        );
        let res = component.handle_mouse(event);
        assert!(res.handled);
        assert!(component.is_expanded());
    }

    #[test]
    fn deferred_args_apply_on_next_render() {
        let mut component = ToolExecutionComponent::new(
            "grep",
            "call_3",
            JsonValue::parse(r#"{"pattern":"old"}"#).expect("valid json"),
            ToolExecutionOptions::default(),
            ToolRendererEntry::builtin("grep"),
            None,
            "/tmp",
        );
        component.update_args(JsonValue::parse(r#"{"pattern":"needle"}"#).expect("valid json"));
        let rendered = component.render(80).join("\n");
        assert!(rendered.contains("needle"));
    }
}
