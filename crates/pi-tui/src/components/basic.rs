// Simple leaf and container components, ported from packages/tui/src/components/.
//
// The straightforward components live here rather than one file each: Spacer, TruncatedText, Text,
// and Box are each a small amount of code with no state machine between them, and splitting them
// would add files without adding clarity. Components with their own behaviour or focus state keep
// their own module.

use crate::component::{Component, MouseEvent, MouseResult, SharedComponent};
use crate::stack::allocate_stack_sizes;
use crate::width::visible_width;
use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

/// A styling callback, e.g. a background painter: takes a line and returns it with escapes.
///
/// The original types these as plain function values. A shared, callable value needs `Rc<dyn Fn>`
/// here, so the alias keeps signatures readable and lets callers name the type.
pub type Styler = Rc<dyn Fn(&str) -> String>;

/// Renders a fixed number of empty lines.
pub struct Spacer {
    lines: usize,
}

impl Spacer {
    /// A spacer of `lines` empty lines.
    pub fn new(lines: usize) -> Self {
        Self { lines }
    }

    /// Change the number of empty lines.
    pub fn set_lines(&mut self, lines: usize) {
        self.lines = lines;
    }
}

impl Component for Spacer {
    fn render(&self, _width: usize) -> Vec<String> {
        vec![String::new(); self.lines]
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Renders one line, truncated to the viewport width with an ellipsis.
///
/// Only the first line of the text is used: this component is for single-line labels whose input may
/// contain a newline it must not honour.
pub struct TruncatedText {
    text: String,
    padding_x: usize,
    padding_y: usize,
}

impl TruncatedText {
    /// A truncated label with the given horizontal and vertical padding.
    pub fn new(text: impl Into<String>, padding_x: usize, padding_y: usize) -> Self {
        Self {
            text: text.into(),
            padding_x,
            padding_y,
        }
    }

    /// Replace the text.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
    }
}

impl Component for TruncatedText {
    fn render(&self, width: usize) -> Vec<String> {
        let empty_line = " ".repeat(width);
        let available = width.saturating_sub(self.padding_x * 2).max(1);

        let single_line = match self.text.find('\n') {
            Some(index) => &self.text[..index],
            None => &self.text,
        };
        let display = crate::transform::truncate_to_width(single_line, available, "...", false);

        let padding = " ".repeat(self.padding_x);
        let line_with_padding = format!("{padding}{display}{padding}");
        let padding_needed = width.saturating_sub(visible_width(&line_with_padding));
        let final_line = format!("{line_with_padding}{}", " ".repeat(padding_needed));

        let mut result = Vec::with_capacity(self.padding_y * 2 + 1);
        for _ in 0..self.padding_y {
            result.push(empty_line.clone());
        }
        result.push(final_line);
        for _ in 0..self.padding_y {
            result.push(empty_line.clone());
        }
        result
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Displays multi-line text, word-wrapped to the viewport width and padded to full width.
///
/// The wrapped lines are cached against (text, width) because renderers call `render` on every
/// frame and wrapping is the expensive part of a text-heavy screen.
pub struct Text {
    text: String,
    padding_x: usize,
    padding_y: usize,
    custom_bg: Option<Styler>,
    cache: RefCell<Option<CachedText>>,
    /// Bumped whenever anything that shapes the lines changes, so the cache is validated in constant
    /// time instead of comparing the text on every frame.
    version: std::cell::Cell<u64>,
}

struct CachedText {
    version: u64,
    width: usize,
    lines: Rc<Vec<String>>,
}

impl Text {
    /// Text with the given padding and an optional background painter.
    pub fn new(
        text: impl Into<String>,
        padding_x: usize,
        padding_y: usize,
        custom_bg: Option<Styler>,
    ) -> Self {
        Self {
            text: text.into(),
            padding_x,
            padding_y,
            custom_bg,
            cache: RefCell::new(None),
            version: std::cell::Cell::new(0),
        }
    }

    /// Replace the text, keeping the cached lines when it did not change.
    ///
    /// Renderers often set the same text on every update; comparing first keeps their frame cache
    /// intact instead of forcing a rewrap.
    pub fn set_text(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text == self.text {
            return;
        }
        self.text = text;
        self.bump_version();
    }

    /// The current text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Set the background painter.
    pub fn set_custom_bg(&mut self, custom_bg: Option<Styler>) {
        self.custom_bg = custom_bg;
        self.bump_version();
    }

    /// Drop the cached lines and note that the next render must rebuild them.
    fn bump_version(&mut self) {
        self.version.set(self.version.get().wrapping_add(1));
        *self.cache.borrow_mut() = None;
    }

    /// Set the horizontal padding.
    pub fn set_padding_x(&mut self, padding_x: usize) {
        self.padding_x = padding_x;
        self.invalidate();
    }
}

impl Text {
    /// The wrapped lines, shared with the cache so a frame does not copy them.
    fn render_shared(&self, width: usize) -> Rc<Vec<String>> {
        if let Some(cache) = self.cache.borrow().as_ref() {
            if cache.version == self.version.get() && cache.width == width {
                return Rc::clone(&cache.lines);
            }
        }

        // Nothing to draw for blank text, which keeps an empty Text from adding padding.
        if self.text.trim().is_empty() {
            let lines = Rc::new(Vec::new());
            *self.cache.borrow_mut() = Some(CachedText {
                version: self.version.get(),
                width,
                lines: Rc::clone(&lines),
            });
            return lines;
        }

        let normalized = self.text.replace('\t', "   ");
        // Reduce the margins when the viewport is too narrow for them.
        let padding_x = self.padding_x.min(width.saturating_sub(1) / 2);
        let content_width = width.saturating_sub(padding_x * 2).max(1);
        let wrapped = crate::transform::wrap_text_with_ansi(&normalized, content_width);

        let margin = " ".repeat(padding_x);
        let mut content_lines = Vec::with_capacity(wrapped.len());
        for line in &wrapped {
            let line_with_margins = format!("{margin}{line}{margin}");
            match &self.custom_bg {
                Some(bg) => content_lines.push(crate::transform::apply_background_to_line(
                    &line_with_margins,
                    width,
                    &**bg,
                )),
                None => {
                    let padding_needed = width.saturating_sub(visible_width(&line_with_margins));
                    content_lines
                        .push(format!("{line_with_margins}{}", " ".repeat(padding_needed)));
                }
            }
        }

        let empty_line = " ".repeat(width);
        let mut result = Vec::with_capacity(content_lines.len() + self.padding_y * 2);
        for _ in 0..self.padding_y {
            result.push(match &self.custom_bg {
                Some(bg) => crate::transform::apply_background_to_line(&empty_line, width, &**bg),
                None => empty_line.clone(),
            });
        }
        result.extend(content_lines);
        for _ in 0..self.padding_y {
            result.push(match &self.custom_bg {
                Some(bg) => crate::transform::apply_background_to_line(&empty_line, width, &**bg),
                None => empty_line.clone(),
            });
        }

        let lines = Rc::new(if result.is_empty() {
            vec![String::new()]
        } else {
            result
        });
        *self.cache.borrow_mut() = Some(CachedText {
            version: self.version.get(),
            width,
            lines: Rc::clone(&lines),
        });
        lines
    }
}

impl Component for Text {
    fn render(&self, width: usize) -> Vec<String> {
        (*Text::render_shared(self, width)).clone()
    }

    fn render_shared(&self, width: usize) -> Rc<Vec<String>> {
        Text::render_shared(self, width)
    }

    fn invalidate(&mut self) {
        *self.cache.borrow_mut() = None;
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// A container that pads and paints all of its children.
///
/// The cache mirrors the original's `RenderCache`: it is keyed by the child lines' identity, the
/// width, and a *sample* of the background painter's output. The sample is what lets `set_bg` skip
/// invalidation and still repaint: swapping the painter changes the sample string, so the cache
/// misses. Comparing the `Styler` itself would not work, because two closures are never equal.
pub struct Box {
    children: Vec<SharedComponent>,
    padding_x: usize,
    padding_y: usize,
    bg: Option<Styler>,
    cache: RefCell<Option<BoxCache>>,
}

struct BoxCache {
    /// The width the frame was painted at.
    width: usize,
    /// The concatenated child lines, un-padded, as the cache key.
    ///
    /// Kept rather than only the painted lines because the original's validity check compares
    /// child-line array identity, and the port's equivalent is comparing the rendered lines.
    child_lines: Vec<String>,
    /// The background painter's output for a fixed sample string, or `None` with no painter.
    bg_sample: Option<String>,
    /// The painted frame, returned as-is on a hit.
    lines: Vec<String>,
}

/// The string both sides feed the background painter to detect that it changed.
const BG_SAMPLE: &str = "test";

impl Box {
    /// An empty box with the given padding and optional background painter.
    pub fn new(padding_x: usize, padding_y: usize, bg: Option<Styler>) -> Self {
        Self {
            children: Vec::new(),
            padding_x,
            padding_y,
            bg,
            cache: RefCell::new(None),
        }
    }

    /// The background painter's output for the cache sample, as the original samples it.
    fn bg_sample(&self) -> Option<String> {
        self.bg.as_ref().map(|bg| bg(BG_SAMPLE))
    }

    /// Add a child.
    pub fn add_child(&mut self, component: SharedComponent) {
        self.children.push(component);
        self.invalidate();
    }

    /// Remove the first occurrence of a child.
    pub fn remove_child(&mut self, component: &SharedComponent) {
        if let Some(index) = self
            .children
            .iter()
            .position(|child| Rc::ptr_eq(child, component))
        {
            self.children.remove(index);
            self.invalidate();
        }
    }

    /// Remove every child.
    pub fn clear(&mut self) {
        self.children.clear();
        self.invalidate();
    }

    /// Set the background painter. The cache is kept, since a background change is detected by
    /// comparing the sample line rather than invalidating.
    pub fn set_bg(&mut self, bg: Option<Styler>) {
        self.bg = bg;
    }

    /// Set the horizontal padding.
    pub fn set_padding_x(&mut self, padding_x: usize) {
        self.padding_x = padding_x;
        self.invalidate();
    }
}

impl Component for Box {
    fn render(&self, width: usize) -> Vec<String> {
        // The original returns nothing at all for a childless box: no padding, no background. A box
        // with padding but no content is an empty region, not a block of blank rows.
        if self.children.is_empty() {
            *self.cache.borrow_mut() = None;
            return Vec::new();
        }

        let content_width = width.saturating_sub(self.padding_x * 2).max(1);
        let mut child_lines: Vec<String> = Vec::new();
        for child in &self.children {
            child_lines.extend(child.borrow().render(content_width));
        }
        if child_lines.is_empty() {
            *self.cache.borrow_mut() = None;
            return Vec::new();
        }

        let bg_sample = self.bg_sample();
        if let Some(cache) = self.cache.borrow().as_ref() {
            // Validity is the original's three-part check: same child lines, same width, and the
            // painter still produces the same sample. The dialogue painter case is why the sample
            // exists at all, since `set_bg` deliberately does not invalidate.
            if cache.width == width
                && cache.bg_sample == bg_sample
                && cache.child_lines == child_lines
            {
                return cache.lines.clone();
            }
        }

        // Padding is applied on top of the unpadded child lines, so the cache key above stays the
        // raw child output and an unchanged child subtree keeps hitting its own cache.
        let paint = |line: &str| -> String {
            match &self.bg {
                Some(bg) => crate::transform::apply_background_to_line(line, width, &**bg),
                None => {
                    let needed = width.saturating_sub(visible_width(line));
                    format!("{line}{}", " ".repeat(needed))
                }
            }
        };

        let mut result = Vec::with_capacity(child_lines.len() + self.padding_y * 2);
        for _ in 0..self.padding_y {
            result.push(paint(""));
        }
        let margin = " ".repeat(self.padding_x);
        for line in &child_lines {
            result.push(paint(&format!("{margin}{line}")));
        }
        for _ in 0..self.padding_y {
            result.push(paint(""));
        }

        *self.cache.borrow_mut() = Some(BoxCache {
            width,
            child_lines,
            bg_sample,
            lines: result.clone(),
        });
        result
    }

    fn invalidate(&mut self) {
        *self.cache.borrow_mut() = None;
        for child in &self.children {
            child.borrow_mut().invalidate();
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        let content_width = event.width.saturating_sub(self.padding_x * 2).max(1);
        let content_y = event.y - self.padding_y as isize;
        let content_x = event.x - self.padding_x as isize;
        // Clicks in the padding, or to the right of the content, belong to the box itself.
        if content_y < 0 || content_x < 0 || content_x >= content_width as isize {
            return MouseResult::ignored();
        }

        // Dispatch to whichever child covers this row, translating the row into its space.
        let mut child_y = 0isize;
        for child in &self.children {
            let height = child.borrow().render(content_width).len() as isize;
            if content_y >= child_y && content_y < child_y + height {
                let local = MouseEvent {
                    x: content_x,
                    y: content_y - child_y,
                    width: content_width,
                    height: height as usize,
                    ..event
                };
                return child.borrow_mut().handle_mouse(local);
            }
            child_y += height;
        }
        MouseResult::ignored()
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// A container with no padding or painting of its own.
pub struct Container {
    children: Vec<SharedComponent>,
}

impl Container {
    /// An empty container.
    pub fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }

    /// Add a child.
    pub fn add_child(&mut self, component: SharedComponent) {
        self.children.push(component);
    }

    /// Remove the first occurrence of a child.
    pub fn remove_child(&mut self, component: &SharedComponent) {
        if let Some(index) = self
            .children
            .iter()
            .position(|child| Rc::ptr_eq(child, component))
        {
            self.children.remove(index);
        }
    }

    /// Remove every child.
    pub fn clear(&mut self) {
        self.children.clear();
    }

    /// The mounted children.
    pub fn children(&self) -> &[SharedComponent] {
        &self.children
    }
}

impl Default for Container {
    fn default() -> Self {
        Self::new()
    }
}

impl Component for Container {
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        for child in &self.children {
            lines.extend(child.borrow().render(width));
        }
        lines
    }

    fn frame_segments(&self, width: usize) -> Option<Vec<Rc<Vec<String>>>> {
        Some(
            self.children
                .iter()
                .map(|child| child.borrow().render_shared(width))
                .collect(),
        )
    }

    fn invalidate(&mut self) {
        for child in &self.children {
            child.borrow_mut().invalidate();
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        let mut child_y = 0isize;
        for child in &self.children {
            let height = child.borrow().render(event.width).len() as isize;
            if event.y >= child_y && event.y < child_y + height {
                let local = MouseEvent {
                    y: event.y - child_y,
                    height: height as usize,
                    ..event
                };
                return child.borrow_mut().handle_mouse(local);
            }
            child_y += height;
        }
        MouseResult::ignored()
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// A vertical stack that distributes height among its children.
pub struct VStack {
    entries: Vec<crate::layout_node::StackEntry>,
    gap: usize,
}

impl VStack {
    /// A stack with the given children and gap between them.
    pub fn new(children: Vec<SharedComponent>, gap: usize) -> Self {
        Self {
            entries: children
                .into_iter()
                .map(crate::layout_node::StackEntry::new)
                .collect(),
            gap,
        }
    }

    /// A stack built from entries that carry flex parameters.
    pub fn with_entries(entries: Vec<crate::layout_node::StackEntry>, gap: usize) -> Self {
        Self { entries, gap }
    }

    /// Add a child.
    pub fn add_child(&mut self, component: SharedComponent) {
        self.entries
            .push(crate::layout_node::StackEntry::new(component));
    }
}

impl Component for VStack {
    fn render(&self, width: usize) -> Vec<String> {
        let width = width.max(1);
        let viewport = crate::layout_node::LayoutViewport {
            width,
            height: usize::MAX,
        };
        let visible: Vec<&crate::layout_node::StackEntry> = self
            .entries
            .iter()
            .filter(|entry| entry.is_visible(viewport))
            .collect();
        let rendered: Vec<Vec<String>> = visible
            .iter()
            .map(|entry| entry.component.borrow().render(width))
            .collect();
        let owned: Vec<crate::layout_node::StackEntry> =
            visible.iter().map(|entry| (*entry).clone()).collect();
        let sizes = allocate_stack_sizes(
            &owned,
            &rendered.iter().map(Vec::len).collect::<Vec<_>>(),
            None,
            self.gap,
        );

        let mut lines = Vec::new();
        for (index, child_lines) in rendered.iter().enumerate() {
            if index > 0 {
                for _ in 0..self.gap {
                    lines.push(String::new());
                }
            }
            let size = sizes[index];
            for line in child_lines.iter().take(size) {
                lines.push(line.clone());
            }
            for _ in child_lines.len()..size {
                lines.push(String::new());
            }
        }
        lines
    }

    fn invalidate(&mut self) {
        for entry in &self.entries {
            entry.component.borrow_mut().invalidate();
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn layout_node(&self) -> Option<crate::layout_node::LayoutNode> {
        Some(crate::layout_node::LayoutNode::Vertical(
            crate::layout_node::StackNode {
                entries: self.entries.clone(),
                gap: self.gap,
                // A vertical stack never aligns on its main axis; `stretch` is the original's default.
                align: crate::layout_node::StackAlign::Stretch,
            },
        ))
    }
}

/// A horizontal stack that lays children out side by side.
pub struct HStack {
    entries: Vec<crate::layout_node::StackEntry>,
    gap: usize,
    align: crate::layout_node::StackAlign,
}

impl HStack {
    /// A stack with the given children, gap, and cross-axis alignment.
    pub fn new(
        children: Vec<SharedComponent>,
        gap: usize,
        align: crate::layout_node::StackAlign,
    ) -> Self {
        Self {
            entries: children
                .into_iter()
                .map(crate::layout_node::StackEntry::new)
                .collect(),
            gap,
            align,
        }
    }

    /// Add a child.
    pub fn add_child(&mut self, component: SharedComponent) {
        self.entries
            .push(crate::layout_node::StackEntry::new(component));
    }
}

impl Component for HStack {
    fn render(&self, width: usize) -> Vec<String> {
        let safe_width = width.max(1);
        let viewport = crate::layout_node::LayoutViewport {
            width: safe_width,
            height: usize::MAX,
        };
        let visible: Vec<crate::layout_node::StackEntry> = self
            .entries
            .iter()
            .filter(|entry| entry.is_visible(viewport))
            .cloned()
            .collect();
        if visible.is_empty() {
            return Vec::new();
        }

        // Each child's intrinsic width is the widest line it produces at the full width.
        let intrinsic: Vec<usize> = visible
            .iter()
            .map(|entry| {
                entry
                    .component
                    .borrow()
                    .render(safe_width)
                    .iter()
                    .map(|line| visible_width(line))
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let widths = allocate_stack_sizes(&visible, &intrinsic, Some(safe_width), self.gap);
        let rendered: Vec<Vec<String>> = visible
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                if widths[index] == 0 {
                    Vec::new()
                } else {
                    entry.component.borrow().render(widths[index])
                }
            })
            .collect();

        let height = rendered.iter().map(Vec::len).max().unwrap_or(0);
        let mut result = vec![String::new(); height];
        let mut x = 0usize;
        for (index, lines) in rendered.iter().enumerate() {
            let child_width = widths[index];
            let offset = match self.align {
                crate::layout_node::StackAlign::Stretch | crate::layout_node::StackAlign::Start => {
                    0
                }
                crate::layout_node::StackAlign::Center => (height.saturating_sub(lines.len())) / 2,
                crate::layout_node::StackAlign::End => height.saturating_sub(lines.len()),
            };
            for (row, line) in lines.iter().enumerate() {
                let target = row + offset;
                if target >= result.len() {
                    continue;
                }
                result[target] = crate::composite::composite_line(
                    &result[target],
                    line,
                    x,
                    child_width,
                    safe_width,
                );
            }
            x += child_width + self.gap;
        }
        result
    }

    fn invalidate(&mut self) {
        for entry in &self.entries {
            entry.component.borrow_mut().invalidate();
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn layout_node(&self) -> Option<crate::layout_node::LayoutNode> {
        Some(crate::layout_node::LayoutNode::Horizontal(
            crate::layout_node::StackNode {
                entries: self.entries.clone(),
                gap: self.gap,
                align: self.align,
            },
        ))
    }
}
