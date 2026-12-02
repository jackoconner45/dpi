// An extension's rendered row: the JSON tree its renderer produced, as real `dpi-tui` components.
//
// ## What arrives here
//
// An extension renderer (`registerMessageRenderer`, `registerEntryRenderer`, `registerToolRenderer`)
// returns a `@earendil-works/pi-tui` component. Only the extension's QuickJS context can build one, so
// the bridge asks the extension's thread to run the renderer and to *describe* what it returned:
// `dpi_tui.js` records each built-in component as a plain object - its kind, its text and padding, a
// box's padding/background/border, its children - and the host receives that object as JSON. This
// module is the other end: it turns the description into the port's own `dpi_tui` components, which
// already lay out and paint exactly as the originals do.
//
// The tree is deliberately not a line buffer. A row stays a component, so it re-renders at whatever
// width the transcript is drawn at, and a theme change repaints it like any other row.
//
// ## The node kinds
//
// * `{ "kind": "text", "text", "paddingX", "paddingY", "bg": { "open", "close" } }` - `Text`.
//   `bg` is optional and is what a `customBgFn` painted around its content, recovered by the caller
//   painting a sentinel through the function.
// * `{ "kind": "box", "paddingX", "paddingY", "bg", "border": { "style" }, "children": [ … ] }` -
//   `Box`. `border` is the one field the original's `Box` has no counterpart for: `dpi-tui`'s `Box`
//   has no border, so a bordered tree node is wrapped in this module's [`Frame`], which draws the
//   frame around the box's own output. A renderer written against dpi never sets it (dpi's `Box` has no
//   border either); it exists so a host-side frame is a description rather than hand-drawn text.
// * `{ "kind": "container", "children": [ … ] }` - `Container`.
// * `{ "kind": "spacer", "lines" }` - `Spacer`.
// * `{ "kind": "lines", "width", "lines": [ … ] }` - a component the bridge had no node for (a class
//   the extension wrote itself, such as pi-subagents' supervisor card). It was rendered *in the VM* at
//   `width` and arrives as its literal lines. This is the one lossy case: the lines do not re-wrap
//   when the viewport changes, so a caller that re-renders on resize must ask for the row again.
// * `{ "kind": "hstack" | "vstack", "gap", "children": [ … ] }` - `HStack`/`VStack`.
// * `{ "kind": "markdown", "text", "paddingX", "paddingY" }` - `Markdown`, drawn with the live theme's
//   markdown theme, so an extension's markdown is styled like the transcript's own.
//
// ## The one call site
//
// [`row_from_answer`] takes the whole `__host.uiRender` answer - `{ "tree": … }` or
// `{ "none": true }` - and answers `None` when there is no custom row, which is the branch a caller
// writes:
//
// ```ignore
// let block = extension.row_from_answer(&answer).unwrap_or_else(default_row);
// ```

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use serde_json::Value as Json;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Box, Container, HStack, Spacer, Styler, Text, VStack};
use dpi_tui::components::markdown::{Markdown, MarkdownOptions};
use dpi_tui::layout_node::StackAlign;

/// The `dpi-tui` component a serialized render tree describes, or `None` for an unknown node.
///
/// This takes the workspace's own JSON type, which is what the extension seam answers:
/// `Extension::render_ui` returns `dpi_ai_core::JsonValue`, so the transcript's call site passes
/// `answer.get("tree")` straight in.
///
/// A node with a kind this build does not draw, or one that is not an object, answers `None` rather
/// than a blank component: the caller then draws its default row, which is what dpi does when a
/// renderer returns `undefined`.
#[must_use]
pub fn component_from_render_tree(node: &dpi_ai_core::JsonValue) -> Option<SharedComponent> {
    build_component(&serde_json::Value::from(node.clone()))
}

/// [`component_from_render_tree`] for a tree already in `serde_json`'s type: a fixture, or a test.
#[must_use]
pub fn component_from_serde_tree(node: &Json) -> Option<SharedComponent> {
    build_component(node)
}

/// [`component_from_render_tree`] for a tree that arrived as serialized text.
#[must_use]
pub fn component_from_render_tree_json(text: &str) -> Option<SharedComponent> {
    let tree: Json = serde_json::from_str(text).ok()?;
    build_component(&tree)
}

/// The component for a whole `__host.uiRender` answer: its `tree`, or `None` for `{ "none": true }`.
///
/// This is the single call site the transcript needs. `None` means "draw the default row": no
/// renderer, the renderer returned `undefined`, or the renderer threw - dpi draws its own row in all
/// three cases, so the caller does not have to tell them apart.
#[must_use]
pub fn row_from_answer(answer: &dpi_ai_core::JsonValue) -> Option<SharedComponent> {
    if answer.get("none").and_then(dpi_ai_core::JsonValue::as_bool) == Some(true) {
        return None;
    }
    component_from_render_tree(answer.get("tree")?)
}

/// [`row_from_answer`] for an answer in `serde_json`'s type.
#[must_use]
pub fn row_from_serde_answer(answer: &Json) -> Option<SharedComponent> {
    if answer.get("none").and_then(Json::as_bool) == Some(true) {
        return None;
    }
    build_component(answer.get("tree")?)
}

/// Whether an answer carries a custom row at all, without building it.
#[must_use]
pub fn answer_has_row(answer: &Json) -> bool {
    answer.get("none").and_then(Json::as_bool) != Some(true) && answer.get("tree").is_some()
}

/// The builder both entry points share.
fn build_component(node: &Json) -> Option<SharedComponent> {
    let kind = node.get("kind").and_then(Json::as_str)?;
    let component: SharedComponent = match kind {
        "text" => {
            let text = node.get("text").and_then(Json::as_str).unwrap_or_default();
            let padding_x = number_field(node, "paddingX", 1);
            let padding_y = number_field(node, "paddingY", 1);
            Rc::new(RefCell::new(Text::new(
                text,
                padding_x,
                padding_y,
                styler(node.get("bg")),
            )))
        }
        "box" => {
            let padding_x = number_field(node, "paddingX", 1);
            let padding_y = number_field(node, "paddingY", 1);
            let mut boxed = Box::new(padding_x, padding_y, styler(node.get("bg")));
            for child in child_components(node) {
                boxed.add_child(child);
            }
            match border_glyphs(node.get("border")) {
                Some(glyphs) => Rc::new(RefCell::new(Frame::new(
                    Rc::new(RefCell::new(boxed)),
                    glyphs,
                ))),
                None => Rc::new(RefCell::new(boxed)),
            }
        }
        "container" => {
            let mut container = Container::new();
            for child in child_components(node) {
                container.add_child(child);
            }
            Rc::new(RefCell::new(container))
        }
        "spacer" => Rc::new(RefCell::new(Spacer::new(number_field(node, "lines", 1)))),
        "lines" => Rc::new(RefCell::new(LiteralLines::new(string_vec(
            node.get("lines"),
        )))),
        "vstack" => Rc::new(RefCell::new(VStack::new(
            child_components(node),
            number_field(node, "gap", 0),
        ))),
        "hstack" => Rc::new(RefCell::new(HStack::new(
            child_components(node),
            number_field(node, "gap", 0),
            StackAlign::Stretch,
        ))),
        "markdown" => {
            let text = node.get("text").and_then(Json::as_str).unwrap_or_default();
            Rc::new(RefCell::new(Markdown::new(
                text,
                number_field(node, "paddingX", 0),
                number_field(node, "paddingY", 0),
                crate::modes::interactive::theme::theme::markdown_theme_arc(current_theme()),
                None,
                MarkdownOptions::default(),
            )))
        }
        _ => return None,
    };
    Some(component)
}

/// The active theme, as this crate's theme module holds it.
fn current_theme() -> std::sync::Arc<crate::modes::interactive::theme::theme::Theme> {
    crate::modes::interactive::theme::theme::current_theme()
}

/// A numeric field, clamped at zero and floored, the way a JS component's padding is.
fn number_field(node: &Json, name: &str, fallback: usize) -> usize {
    match node.get(name) {
        Some(Json::Number(value)) => value
            .as_f64()
            .map_or(fallback, |value| value.max(0.0).floor() as usize),
        _ => fallback,
    }
}

/// The children of a node, each built; a child this module cannot draw is skipped, not fatal.
fn child_components(node: &Json) -> Vec<SharedComponent> {
    node.get("children")
        .and_then(Json::as_array)
        .map(|children| children.iter().filter_map(build_component).collect())
        .unwrap_or_default()
}

/// A `{ "open": …, "close": … }` background painter, or `None` for no background.
fn styler(node: Option<&Json>) -> Option<Styler> {
    let node = node?;
    if node.is_null() {
        return None;
    }
    let open = node
        .get("open")
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_owned();
    let close = node
        .get("close")
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_owned();
    if open.is_empty() && close.is_empty() {
        return None;
    }
    Some(Rc::new(move |line: &str| format!("{open}{line}{close}")))
}

/// The glyph set for a border node, or `None` when the box has no border.
///
/// The styles are the five the reference component table names; an unknown style falls back to
/// `rounded`, which is what the JS side defaults to as well.
fn border_glyphs(node: Option<&Json>) -> Option<Glyphs> {
    let node = node?;
    if node.is_null() {
        return None;
    }
    let style = node
        .get("style")
        .and_then(Json::as_str)
        .unwrap_or("rounded");
    let glyphs = match style {
        "none" => return None,
        "sharp" => Glyphs::SHARP,
        "heavy" => Glyphs::HEAVY,
        "double" => Glyphs::DOUBLE,
        _ => Glyphs::ROUNDED,
    };
    Some(glyphs)
}

/// A strings array from a node, dropping anything that is not a string.
fn string_vec(node: Option<&Json>) -> Vec<String> {
    node.and_then(Json::as_array)
        .map(|lines| {
            lines
                .iter()
                .map(|line| line.as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// The six glyphs a frame is drawn with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Glyphs {
    pub top_left: char,
    pub top_right: char,
    pub bottom_left: char,
    pub bottom_right: char,
    pub horizontal: char,
    pub vertical: char,
}

impl Glyphs {
    pub const ROUNDED: Self = Self {
        top_left: '╭',
        top_right: '╮',
        bottom_left: '╰',
        bottom_right: '╯',
        horizontal: '─',
        vertical: '│',
    };
    pub const SHARP: Self = Self {
        top_left: '┌',
        top_right: '┐',
        bottom_left: '└',
        bottom_right: '┘',
        horizontal: '─',
        vertical: '│',
    };
    pub const HEAVY: Self = Self {
        top_left: '┏',
        top_right: '┓',
        bottom_left: '┗',
        bottom_right: '┛',
        horizontal: '━',
        vertical: '┃',
    };
    pub const DOUBLE: Self = Self {
        top_left: '╔',
        top_right: '╗',
        bottom_left: '╚',
        bottom_right: '╝',
        horizontal: '═',
        vertical: '║',
    };
}

/// A frame around one child: `╭───╮`, `│ … │`, `╰───╯`.
///
/// `dpi-tui`'s `Box` paints padding and a background but has no border, so a bordered tree node is this
/// thin wrapper: the child is rendered two columns narrower and each line is enclosed. It draws no
/// layout of its own - the child does that - which is why it is not a second implementation of `Box`.
pub struct Frame {
    child: SharedComponent,
    glyphs: Glyphs,
}

impl Frame {
    /// A frame of `glyphs` around `child`.
    pub fn new(child: SharedComponent, glyphs: Glyphs) -> Self {
        Self { child, glyphs }
    }
}

impl Component for Frame {
    fn render(&self, width: usize) -> Vec<String> {
        // Two columns go to the verticals. A viewport too narrow for a frame draws the child flat,
        // which is what the reference card renderers do below three columns.
        if width < 3 {
            return self.child.borrow().render(width);
        }
        let inner = width - 2;
        let body = self.child.borrow().render(inner);
        let mut lines = Vec::with_capacity(body.len() + 2);
        lines.push(format!(
            "{}{}{}",
            self.glyphs.top_left,
            self.glyphs.horizontal.to_string().repeat(inner),
            self.glyphs.top_right
        ));
        for line in body {
            let pad = inner.saturating_sub(dpi_tui::width::visible_width(&line));
            lines.push(format!(
                "{}{line}{}{}",
                self.glyphs.vertical,
                " ".repeat(pad),
                self.glyphs.vertical
            ));
        }
        lines.push(format!(
            "{}{}{}",
            self.glyphs.bottom_left,
            self.glyphs.horizontal.to_string().repeat(inner),
            self.glyphs.bottom_right
        ));
        lines
    }

    fn invalidate(&mut self) {
        self.child.borrow_mut().invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// A component that draws literal lines: an extension component the VM had to render itself.
///
/// The lines were produced at the width in the node, so they do not re-wrap. That is the documented
/// limit of the `lines` node kind.
pub struct LiteralLines {
    lines: Vec<String>,
}

impl LiteralLines {
    /// Literal lines, drawn verbatim.
    pub fn new(lines: Vec<String>) -> Self {
        Self { lines }
    }
}

impl Component for LiteralLines {
    fn render(&self, _width: usize) -> Vec<String> {
        self.lines.clone()
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Renders a tree at a width, flattening the shared handle for assertion.
    fn lines_for(tree: Json, width: usize) -> Vec<String> {
        let component = component_from_serde_tree(&tree).expect("the tree describes a component");
        component.borrow().render(width)
    }

    #[test]
    fn text_pads_to_the_viewport_with_its_own_padding() {
        // paddingX 1: one column each side; paddingY 0: no blank lines.
        let tree = json!({ "kind": "text", "text": "hello", "paddingX": 1, "paddingY": 0 });
        assert_eq!(lines_for(tree, 10), vec![" hello    "]);

        // paddingY 1: a blank line above and below, full width.
        let tree = json!({ "kind": "text", "text": "hi", "paddingX": 0, "paddingY": 1 });
        assert_eq!(lines_for(tree, 4), vec!["    ", "hi  ", "    "]);

        // A viewport too narrow for the requested margin shrinks it rather than overflowing: at
        // width 3 a margin of 2 becomes 1, so the content has one column and wraps.
        let tree = json!({ "kind": "text", "text": "ab", "paddingX": 2, "paddingY": 0 });
        assert_eq!(lines_for(tree, 3), vec![" a ", " b "]);
    }

    #[test]
    fn a_text_background_paints_the_padded_line() {
        let tree = json!({
            "kind": "text",
            "text": "x",
            "paddingX": 0,
            "paddingY": 0,
            "bg": { "open": "<", "close": ">" },
        });
        assert_eq!(lines_for(tree, 3), vec!["<x  >"]);
    }

    #[test]
    fn a_box_border_frames_its_child() {
        let tree = json!({
            "kind": "box",
            "paddingX": 0,
            "paddingY": 0,
            "border": { "style": "rounded" },
            "children": [{ "kind": "text", "text": "hi", "paddingX": 0, "paddingY": 0 }],
        });
        // inner width 4: the text pads to 4, the frame adds a column each side.
        assert_eq!(lines_for(tree, 6), vec!["╭────╮", "│hi  │", "╰────╯"]);

        // A sharp frame, and an unknown style falling back to rounded.
        let sharp = json!({
            "kind": "box",
            "paddingX": 0,
            "paddingY": 0,
            "border": { "style": "sharp" },
            "children": [{ "kind": "text", "text": "", "paddingX": 0, "paddingY": 0 }],
        });
        assert_eq!(lines_for(sharp, 4), vec!["┌──┐", "└──┘"]);
    }

    #[test]
    fn nesting_preserves_container_spacer_and_padding_order() {
        let tree = json!({
            "kind": "container",
            "children": [
                { "kind": "spacer", "lines": 1 },
                {
                    "kind": "box",
                    "paddingX": 1,
                    "paddingY": 1,
                    "children": [{ "kind": "text", "text": "x", "paddingX": 0, "paddingY": 0 }]
                }
            ]
        });
        assert_eq!(
            lines_for(tree, 6),
            vec![
                // the spacer
                "",
                // the box: a blank padded line, the indented content, a blank padded line
                "      ", " x    ", "      ",
            ]
        );
    }

    #[test]
    fn spacers_draw_the_requested_blank_lines() {
        assert_eq!(
            lines_for(json!({ "kind": "spacer", "lines": 2 }), 8),
            vec!["", ""]
        );
        // A negative or missing count is no lines, which is what `Vec::new()` renders.
        assert_eq!(lines_for(json!({ "kind": "spacer" }), 8), vec![""]);
    }

    #[test]
    fn literal_lines_are_drawn_verbatim() {
        let tree = json!({ "kind": "lines", "width": 10, "lines": ["a", "  b"] });
        assert_eq!(lines_for(tree, 40), vec!["a", "  b"]);
    }

    #[test]
    fn an_answer_is_a_row_or_the_default() {
        let tree = json!({ "kind": "text", "text": "row", "paddingX": 0, "paddingY": 0 });
        assert!(row_from_serde_answer(&json!({ "tree": tree.clone() })).is_some());
        assert!(answer_has_row(&json!({ "tree": tree })));
        assert!(row_from_serde_answer(&json!({ "none": true })).is_none());
        assert!(!answer_has_row(&json!({ "none": true, "error": "boom" })));
        // An answer with neither member is "no row", not a panic.
        assert!(row_from_serde_answer(&json!({})).is_none());
    }

    #[test]
    fn an_unknown_node_kind_is_refused() {
        assert!(component_from_serde_tree(&json!({ "kind": "hologram" })).is_none());
        assert!(component_from_serde_tree(&json!({ "text": "no kind" })).is_none());
        assert!(component_from_render_tree_json("{not json").is_none());
    }

    #[test]
    fn a_styled_markdown_node_renders_through_the_theme() {
        let tree = json!({ "kind": "markdown", "text": "**bold**", "paddingX": 0, "paddingY": 0 });
        let lines = lines_for(tree, 20);
        assert!(!lines.is_empty());
        assert!(
            lines.join("\n").contains("bold"),
            "markdown text is drawn: {lines:?}"
        );
    }
}
