// Layout walking: turn a component tree into positioned boxes, then paint them.
//
// Ported from layout.ts. The alt-screen renderer uses this instead of rendering containers
// top-down, because a fullscreen viewport needs to know every box's rectangle up front: scrolling,
// mouse hit-testing, and scrollbar placement all work from the boxes rather than from the painted
// lines.
//
// A walk happens in two passes. `layout_component` measures and positions, caching each component's
// output per width so a component asked its size twice renders once. `paint_box` then composites
// the cached lines into the screen rows, clipping to each box.
//
// Deviation: the original caches by object identity (`Map<Component, Map<number, lines>>`). A
// `SharedComponent` is an `Rc`, so identity is the pointer, and the cache is keyed by that.

use crate::ansi::{ansi_code_len, extract_ansi_code, get_active_background_ansi};
use crate::component::{Component, SharedComponent};
use crate::components::scroll_view::{ScrollView, ScrollViewScrollbar};
use crate::layout_node::{LayoutNode, LayoutViewport, StackAlign};
use crate::stack::allocate_stack_sizes;
use crate::terminal_image::{
    crop_kitty_image_line, get_kitty_image_metadata, get_max_kitty_image_rows, is_image_line,
};
use crate::transform::{
    GraphemeBounds, ansi_code_run_before, get_grapheme_cell_range, grapheme_bounds_at,
    slice_by_column,
};
use crate::width::{grapheme_width, graphemes, is_printable_ascii, visible_width};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// A rectangle in layout coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayoutRect {
    pub x: isize,
    pub y: isize,
    pub width: usize,
    pub height: usize,
}

impl LayoutRect {
    /// The overlapping area of two rectangles; empty when they do not overlap.
    pub fn intersect(&self, other: &LayoutRect) -> LayoutRect {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = (self.x + self.width as isize).min(other.x + other.width as isize);
        let bottom = (self.y + self.height as isize).min(other.y + other.height as isize);
        LayoutRect {
            x,
            y,
            width: (right - x).max(0) as usize,
            height: (bottom - y).max(0) as usize,
        }
    }

    /// Whether a point lies inside the rectangle.
    pub fn contains(&self, x: isize, y: isize) -> bool {
        x >= self.x
            && x < self.x + self.width as isize
            && y >= self.y
            && y < self.y + self.height as isize
    }
}

/// A component placed on screen, with the clip region it paints into.
pub struct LayoutBox {
    pub component: SharedComponent,
    pub rect: LayoutRect,
    pub clip: LayoutRect,
    pub children: Vec<LayoutBox>,
    /// Rendered lines, for a leaf box. Shared with the frame cache, so a box painting cached output
    /// does not copy it.
    pub lines: Option<RenderedLines>,
    /// Rows to skip into `lines`, so a box shorter than its output shows the part with the cursor.
    pub line_offset: usize,
    /// Painting order; higher layers paint last.
    pub layer: u32,
    /// The scroll view when this box is one, for scrollbars and hit testing.
    pub scroll_view: Option<SharedComponent>,
    /// The child's rendered lines at the scroll content width, before scrolling, for search,
    /// selection and image cropping.
    pub scroll_content_lines: Option<RenderedLines>,
}

impl LayoutBox {
    /// Depth-first search for the box belonging to a component.
    pub fn find(&self, component: &SharedComponent) -> Option<&LayoutBox> {
        if Rc::ptr_eq(&self.component, component) {
            return Some(self);
        }
        for child in &self.children {
            if let Some(found) = child.find(component) {
                return Some(found);
            }
        }
        None
    }

    /// Walk every box, outermost first.
    pub fn visit(&self, f: &mut impl FnMut(&LayoutBox)) {
        f(self);
        for child in &self.children {
            child.visit(f);
        }
    }
}

/// A box's rendered lines: one flat buffer, or the segments it is made of.
///
/// A component that only concatenates its children reports segments, so a frame that changed one
/// part never copies the lines of the parts that stayed the same. Painting and measuring only read
/// the lines in order, which both shapes answer the same way.
#[derive(Clone)]
pub enum RenderedLines {
    /// One buffer, as a component with its own output produces.
    Flat(Rc<Vec<String>>),
    /// A concatenation of shared parts, as a plain container produces.
    Segmented(Rc<Vec<Rc<Vec<String>>>>),
}

impl RenderedLines {
    /// How many lines the box has.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Flat(lines) => lines.len(),
            Self::Segmented(segments) => segments.iter().map(|segment| segment.len()).sum(),
        }
    }

    /// Whether the box has no lines.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// One line by index, counting across segments.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&str> {
        match self {
            Self::Flat(lines) => lines.get(index).map(String::as_str),
            Self::Segmented(segments) => {
                let mut remaining = index;
                for segment in segments.iter() {
                    if remaining < segment.len() {
                        return segment.get(remaining).map(String::as_str);
                    }
                    remaining -= segment.len();
                }
                None
            }
        }
    }

    /// Every line in order.
    pub fn iter(&self) -> Box<dyn Iterator<Item = &String> + '_> {
        match self {
            Self::Flat(lines) => Box::new(lines.iter()),
            Self::Segmented(segments) => {
                Box::new(segments.iter().flat_map(|segment| segment.iter()))
            }
        }
    }

    /// The lines as one buffer, which the search and selection code needs; it copies segments.
    #[must_use]
    pub fn to_flat(&self) -> Vec<String> {
        match self {
            Self::Flat(lines) => (**lines).clone(),
            Self::Segmented(_) => self.iter().cloned().collect(),
        }
    }
}

/// Cache of rendered output, keyed by component identity and width.
///
/// The lines are shared rather than copied: a scroll frame hits this cache once per component, and
/// the transcript document alone is thousands of lines, so a copy per hit would cost more than the
/// whole paint.
pub type LayoutRenderCache = HashMap<usize, HashMap<usize, RenderedLines>>;

/// One laid-out and painted frame.
pub struct LayoutFrame {
    pub root: LayoutBox,
    pub width: usize,
    pub height: usize,
    pub lines: Vec<String>,
    /// The scroll view the viewport keys scroll, or the first one laid out.
    pub primary_scroll_view: Option<SharedComponent>,
    pub render_cache: LayoutRenderCache,
}

/// The scrollbar's position, in the same shape as `getScrollbarGeometry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarGeometry {
    pub column: isize,
    pub track_top: isize,
    pub track_height: usize,
    pub thumb_top: isize,
    pub thumb_height: usize,
    pub max_scroll_top: usize,
}

/// Render one component into the shape its lines are kept in.
fn render_lines(component: &SharedComponent, width: usize) -> RenderedLines {
    let segments = { component.borrow().frame_segments(width) };
    match segments {
        Some(segments) => RenderedLines::Segmented(Rc::new(segments)),
        None => RenderedLines::Flat(component.borrow().render_shared(width)),
    }
}

/// Everything a walk needs besides the tree.
struct LayoutContext<'a> {
    viewport: LayoutViewport,
    render_cache: LayoutRenderCache,
    /// Output from an earlier frame with unchanged content; shared into the cache when used.
    reusable: Option<&'a LayoutRenderCache>,
    primary_scroll_view: Option<SharedComponent>,
}

impl LayoutContext<'_> {
    /// Render a component at a width, reusing earlier output when possible.
    fn render(&mut self, component: &SharedComponent, width: usize) -> RenderedLines {
        let safe_width = width.max(1);
        // Fat pointers cannot be cast to usize directly, so key on the data pointer alone.
        let key = Rc::as_ptr(component).cast::<()>() as usize;
        if let Some(lines) = self
            .render_cache
            .get(&key)
            .and_then(|by_width| by_width.get(&safe_width))
        {
            return lines.clone();
        }
        let reused = self
            .reusable
            .and_then(|cache| cache.get(&key))
            .and_then(|by_width| by_width.get(&safe_width))
            .cloned();
        let lines = match reused {
            Some(lines) => lines,
            // Shared, not copied: a caching component hands back its own buffer, and a plain
            // container hands back its children's.
            None => render_lines(component, safe_width),
        };
        self.render_cache
            .entry(key)
            .or_default()
            .insert(safe_width, lines.clone());
        lines
    }

    fn measure_height(&mut self, component: &SharedComponent, width: usize) -> usize {
        self.render(component, width).len()
    }

    fn measure_width(&mut self, component: &SharedComponent, width: usize) -> usize {
        let lines = self.render(component, width);
        lines
            .iter()
            .map(|line| visible_width(line))
            .max()
            .unwrap_or(0)
    }
}

/// Run `f` on a component that is a scroll view, if it is one.
///
/// The scroll state is a `ScrollView` implementation detail, so the walker reaches it through the
/// downcast hook rather than through the component trait.
pub fn with_scroll_view<R>(
    component: &SharedComponent,
    f: impl FnOnce(&mut ScrollView) -> R,
) -> Option<R> {
    let mut borrowed = component.borrow_mut();
    borrowed.as_any_mut().downcast_mut::<ScrollView>().map(f)
}

/// Recompute clips for a subtree after a move.
fn update_clips(box_: &mut LayoutBox, parent_clip: LayoutRect) {
    box_.clip = parent_clip.intersect(&box_.rect);
    for child in &mut box_.children {
        let clip = box_.clip;
        update_clips(child, clip);
    }
}

/// Move a subtree vertically, as a scroll view does when its offset changes.
fn translate_box(box_: &mut LayoutBox, delta_y: isize) {
    box_.rect.y += delta_y;
    for child in &mut box_.children {
        translate_box(child, delta_y);
    }
}

/// The layout node a component exposes, if it is a container.
fn layout_node(component: &SharedComponent) -> Option<LayoutNode> {
    component.borrow().layout_node()
}

/// Lay out one component and its subtree.
fn layout_component(
    context: &mut LayoutContext<'_>,
    component: &SharedComponent,
    x: isize,
    y: isize,
    width: usize,
    height: Option<usize>,
    clip: LayoutRect,
) -> LayoutBox {
    let safe_width = width.max(1);
    let node = layout_node(component);

    let Some(node) = node else {
        let lines = context.render(component, safe_width);
        let allocated_height = height.unwrap_or(lines.len());
        // Show the part of the output that contains the cursor when it does not all fit.
        let mut line_offset = 0usize;
        if lines.len() > allocated_height && allocated_height > 0 {
            let cursor_line = lines
                .iter()
                .position(|line| line.contains(crate::component::CURSOR_MARKER));
            if let Some(cursor_line) = cursor_line {
                if cursor_line >= allocated_height {
                    line_offset = cursor_line - allocated_height + 1;
                }
            }
        }
        let rect = LayoutRect {
            x,
            y,
            width: safe_width,
            height: allocated_height,
        };
        return LayoutBox {
            component: Rc::clone(component),
            rect,
            clip: clip.intersect(&rect),
            children: Vec::new(),
            lines: Some(lines),
            line_offset,
            layer: 0,
            scroll_view: None,
            scroll_content_lines: None,
        };
    };

    match node {
        LayoutNode::Scroll(scroll) => {
            let previous_scroll_top =
                with_scroll_view(component, |view| view.scroll_top()).unwrap_or(0);
            // The content width excludes a scrollbar that takes a column, and the child is
            // positioned at the current offset so painting a row costs no per-row arithmetic.
            let content_width = component.borrow().scroll_content_width(safe_width);
            let mut child_box = layout_component(
                context,
                &scroll.component,
                x,
                y - previous_scroll_top as isize,
                content_width,
                None,
                clip,
            );
            let content_height = child_box.rect.height;
            let viewport_height = height.unwrap_or(content_height);
            let scroll_top = with_scroll_view(component, |view| {
                view.update_layout(content_height, viewport_height);
                view.scroll_top()
            })
            .unwrap_or(previous_scroll_top);
            translate_box(
                &mut child_box,
                previous_scroll_top as isize - scroll_top as isize,
            );
            let is_primary = with_scroll_view(component, |view| view.primary).unwrap_or(false);
            if is_primary || context.primary_scroll_view.is_none() {
                context.primary_scroll_view = Some(Rc::clone(component));
            }
            let rect = LayoutRect {
                x,
                y,
                width: safe_width,
                height: viewport_height,
            };
            let child_clip = clip.intersect(&rect);
            update_clips(&mut child_box, child_clip);
            let content_lines = context.render(&scroll.component, content_width);
            LayoutBox {
                component: Rc::clone(component),
                rect,
                clip: child_clip,
                children: vec![child_box],
                lines: None,
                line_offset: 0,
                layer: 0,
                scroll_view: Some(Rc::clone(component)),
                scroll_content_lines: Some(content_lines),
            }
        }
        LayoutNode::Vertical(stack) => {
            let entries: Vec<crate::layout_node::StackEntry> = stack
                .entries
                .iter()
                .filter(|entry| entry.is_visible(context.viewport))
                .cloned()
                .collect();
            let gap_total = entries.len().saturating_sub(1) * stack.gap;
            let intrinsic: Vec<usize> = entries
                .iter()
                .map(|entry| match entry.basis {
                    Some(basis) => basis,
                    None => context.measure_height(&entry.component, safe_width),
                })
                .collect();
            let sizes = allocate_stack_sizes(&entries, &intrinsic, height, stack.gap);
            let natural_height: usize = sizes.iter().sum::<usize>() + gap_total;
            let allocated_height = height.unwrap_or(natural_height);
            let rect = LayoutRect {
                x,
                y,
                width: safe_width,
                height: allocated_height,
            };
            let box_clip = clip.intersect(&rect);
            let mut children = Vec::with_capacity(entries.len());
            let mut child_y = y;
            for (index, entry) in entries.iter().enumerate() {
                children.push(layout_component(
                    context,
                    &entry.component,
                    x,
                    child_y,
                    safe_width,
                    Some(sizes[index]),
                    box_clip,
                ));
                child_y += sizes[index] as isize + stack.gap as isize;
            }
            LayoutBox {
                component: Rc::clone(component),
                rect,
                clip: box_clip,
                children,
                lines: None,
                line_offset: 0,
                layer: 0,
                scroll_view: None,
                scroll_content_lines: None,
            }
        }
        LayoutNode::Horizontal(stack) => {
            let entries: Vec<crate::layout_node::StackEntry> = stack
                .entries
                .iter()
                .filter(|entry| entry.is_visible(context.viewport))
                .cloned()
                .collect();
            let intrinsic_widths: Vec<usize> = entries
                .iter()
                .map(|entry| match entry.basis {
                    Some(basis) => basis,
                    None => context.measure_width(&entry.component, safe_width),
                })
                .collect();
            let widths =
                allocate_stack_sizes(&entries, &intrinsic_widths, Some(safe_width), stack.gap);
            let intrinsic_heights: Vec<usize> = entries
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    context.measure_height(&entry.component, widths[index].max(1))
                })
                .collect();
            let allocated_height = match height {
                Some(height) => height,
                None => intrinsic_heights.iter().copied().max().unwrap_or(0),
            };
            let rect = LayoutRect {
                x,
                y,
                width: safe_width,
                height: allocated_height,
            };
            let box_clip = clip.intersect(&rect);
            let mut children = Vec::with_capacity(entries.len());
            let mut child_x = x;
            for (index, entry) in entries.iter().enumerate() {
                let natural_child_height = intrinsic_heights[index];
                let (child_height, child_y) = match stack.align {
                    StackAlign::Stretch => (allocated_height, y),
                    StackAlign::Start => (allocated_height.min(natural_child_height), y),
                    StackAlign::Center => {
                        let child_height = allocated_height.min(natural_child_height);
                        (
                            child_height,
                            y + (allocated_height - child_height) as isize / 2,
                        )
                    }
                    StackAlign::End => {
                        let child_height = allocated_height.min(natural_child_height);
                        (child_height, y + (allocated_height - child_height) as isize)
                    }
                };
                let child_width = widths[index];
                if child_width == 0 {
                    children.push(LayoutBox {
                        component: Rc::clone(&entry.component),
                        rect: LayoutRect {
                            x: child_x,
                            y: child_y,
                            width: 0,
                            height: child_height,
                        },
                        clip: LayoutRect {
                            x: child_x,
                            y: child_y,
                            width: 0,
                            height: 0,
                        },
                        children: Vec::new(),
                        lines: None,
                        line_offset: 0,
                        layer: 0,
                        scroll_view: None,
                        scroll_content_lines: None,
                    });
                } else {
                    children.push(layout_component(
                        context,
                        &entry.component,
                        child_x,
                        child_y,
                        child_width,
                        Some(child_height),
                        box_clip,
                    ));
                }
                child_x += child_width as isize + stack.gap as isize;
            }
            LayoutBox {
                component: Rc::clone(component),
                rect,
                clip: box_clip,
                children,
                lines: None,
                line_offset: 0,
                layer: 0,
                scroll_view: None,
                scroll_content_lines: None,
            }
        }
    }
}

/// Paint a box's lines into the screen rows.
fn paint_box(box_: &LayoutBox, screen: &mut [String], total_width: usize) {
    if let Some(lines) = &box_.lines {
        let first_row = box_.rect.y.max(box_.clip.y).max(0);
        let last_row = (box_.rect.y + box_.rect.height as isize)
            .min(box_.clip.y + box_.clip.height as isize)
            .min(screen.len() as isize);
        for row in first_row..last_row {
            let source_index = box_.line_offset + (row - box_.rect.y) as usize;
            let Some(source) = lines.get(source_index) else {
                continue;
            };
            // OSC 133 prompt markers are for the terminal's prompt navigation, not for display.
            let mut line = copy_row(source);
            // A Kitty image extends downward from its line; rows past the box's clip are cut off.
            if let Some(metadata) = get_kitty_image_metadata(&line) {
                let clip_bottom =
                    (screen.len() as isize).min(box_.clip.y + box_.clip.height as isize);
                let visible_rows = (metadata.rows as isize).min(clip_bottom - row).max(0);
                if (visible_rows as usize) < metadata.rows {
                    line = crop_kitty_image_line(&line, 0, visible_rows as i64);
                }
            }
            let target = &mut screen[row as usize];
            // A full-width box painting onto an untouched row can be assigned directly; compositing
            // would rebuild the row through segmentation every frame.
            if box_.rect.x == 0
                && box_.rect.width >= total_width
                && (is_image_line(&line) || target.is_empty())
            {
                *target = line;
            } else {
                *target = crate::composite::composite_line(
                    target,
                    &line,
                    box_.rect.x.max(0) as usize,
                    box_.rect.width,
                    total_width,
                );
            }
        }
    }
    for child in &box_.children {
        paint_box(child, screen, total_width);
    }

    if let (Some(scroll_view), Some(content_lines)) =
        (&box_.scroll_view, &box_.scroll_content_lines)
    {
        let scroll_top = with_scroll_view(scroll_view, |view| view.scroll_top()).unwrap_or(0);
        if scroll_top > 0 && box_.rect.height > 0 {
            // Find the nearest image line above the viewport. Placeholder rows below an image line
            // may contain padding, borders or side-by-side text, so the search is bounded by the
            // tallest registered image rather than by row content.
            let min_row = scroll_top.saturating_sub(get_max_kitty_image_rows());
            for image_row in (min_row..scroll_top).rev() {
                let image_line = content_lines.get(image_row).unwrap_or("");
                if !is_image_line(image_line) {
                    continue;
                }
                let Some(metadata) = get_kitty_image_metadata(image_line) else {
                    continue;
                };
                let hidden_rows = scroll_top - image_row;
                if hidden_rows < metadata.rows {
                    let visible_rows = box_.rect.height.min(metadata.rows - hidden_rows);
                    let cropped =
                        crop_kitty_image_line(image_line, hidden_rows as i64, visible_rows as i64);
                    if box_.rect.x == 0 && box_.rect.width >= total_width {
                        if let Some(row) = screen.get_mut(box_.rect.y.max(0) as usize) {
                            *row = cropped;
                        }
                    }
                }
                break;
            }
        }
    }

    paint_scrollbar(box_, screen, total_width);
}

/// Written before a scrollbar glyph: reset SGR and close any hyperlink, so the glyph is not tinted by
/// whatever the row had open.
const SCROLLBAR_CELL_RESET: &str = "\x1b[0m\x1b]8;;\x07";

/// Space a row keeps free for a scrollbar glyph and the reset that precedes it.
const SCROLLBAR_CELL_HEADROOM: usize = 32;

/// Replace one cell of a row with a scrollbar glyph, keeping the row's styling.
fn replace_scrollbar_cell(
    line: &mut String,
    column: usize,
    total_width: usize,
    replacement: &str,
    preserve_target_background: bool,
) {
    if is_image_line(line) {
        return;
    }

    // A row that already fits the screen needs no rebuilding: the pieces around the cell are byte
    // ranges, so only the cell itself is walked. This is the case for every ordinary scrollbar row.
    let line_width = visible_width(line);
    if line_width <= total_width {
        // The scrollbar sits in the row's last column, so the cell is the last visible character and
        // is found by a few bytes from the end rather than a walk across the row.
        let mut last_ascii_cell_used = false;
        let bounds = if column + 1 == line_width && line_width > 0 {
            match last_ascii_cell(line) {
                Some(start_byte) => {
                    last_ascii_cell_used = true;
                    Some(GraphemeBounds {
                        start_col: line_width - 1,
                        end_col: line_width,
                        start_byte,
                        end_byte: start_byte + 1,
                    })
                }
                None => grapheme_bounds_at(line, column),
            }
        } else {
            grapheme_bounds_at(line, column)
        };
        let (start_col, end_col, start_byte, end_byte) = match bounds {
            Some(bounds) => (
                bounds.start_col,
                bounds.end_col,
                bounds.start_byte,
                bounds.end_byte,
            ),
            None => (column, column + 1, line.len(), line.len()),
        };
        // The codes written immediately before the cell belong to it, not to the row: the cell's
        // replacement replays the background they set, exactly as the column slices do.
        let (cell_start, target_prefix) = ansi_code_run_before(line, start_byte);
        // Every code the target cell started inside must be replayed before the glyph, so the
        // scrollbar keeps the background the row already had. Without that, the constant is enough
        // and no string is built for it.
        let target_style = preserve_target_background.then(|| {
            format!(
                "{SCROLLBAR_CELL_RESET}{}",
                get_active_background_ansi(target_prefix)
            )
        });
        // The cell starts where the row's last visible column is, so nothing precedes it that could
        // need padding: measuring the prefix again would only re-scan the row.
        let before_padding = if last_ascii_cell_used {
            0
        } else {
            start_col.saturating_sub(visible_width(&line[..cell_start]))
        };
        let cell_padding_before = column.saturating_sub(start_col);
        let cell_padding_after = end_col.saturating_sub(column + 1);
        // The cell and its styling are replaced inside the row: moving the tail is cheaper than
        // rebuilding the whole row for one glyph, and the row keeps its buffer.
        let mut inserted = String::with_capacity(
            replacement.len() + before_padding + cell_padding_before + cell_padding_after + 24,
        );
        inserted.extend(std::iter::repeat_n(' ', before_padding));
        inserted.push_str(target_style.as_deref().unwrap_or(SCROLLBAR_CELL_RESET));
        inserted.extend(std::iter::repeat_n(' ', cell_padding_before));
        inserted.push_str(replacement);
        inserted.extend(std::iter::repeat_n(' ', cell_padding_after));
        line.replace_range(cell_start..end_byte, &inserted);
        return;
    }

    // A row wider than the screen has to be cut down, so it is walked column by column and only what
    // fits is emitted.
    let grapheme = get_grapheme_cell_range(line, column);
    let start = grapheme.map(|range| range.0).unwrap_or(column);
    let end = grapheme.map(|range| range.1).unwrap_or(column + 1);
    let mut before = String::with_capacity(line.len());
    let mut after = String::new();
    let mut target_prefix = String::new();
    let mut collecting_target_codes = true;
    let mut current_col = 0usize;
    let mut index = 0usize;
    let bytes = line.as_bytes();
    while index < line.len() {
        if let Some(ansi) = extract_ansi_code(line, index) {
            if current_col < start {
                before.push_str(ansi.code);
            } else if current_col < end {
                if collecting_target_codes {
                    target_prefix.push_str(ansi.code);
                }
            } else {
                after.push_str(ansi.code);
            }
            index += ansi.len;
            continue;
        }

        let mut text_end = index;
        while text_end < line.len() && ansi_code_len(bytes, text_end) == 0 {
            text_end += line[text_end..].chars().next().map_or(1, char::len_utf8);
        }
        let text = &line[index..text_end];
        if is_printable_ascii(text) {
            // One byte is one cell, so the column ranges map straight onto bytes.
            for byte in text.bytes() {
                if current_col < start {
                    before.push(byte as char);
                } else if current_col < end {
                    collecting_target_codes = false;
                } else if current_col < total_width {
                    after.push(byte as char);
                }
                current_col += 1;
            }
        } else {
            for segment in graphemes(text) {
                let width = grapheme_width(segment);
                if current_col < start && current_col + width <= start {
                    before.push_str(segment);
                } else if current_col >= end && current_col + width <= total_width {
                    after.push_str(segment);
                } else if current_col >= start && current_col < end {
                    collecting_target_codes = false;
                }
                current_col += width;
            }
        }
        index = text_end;
    }
    let before_padding = " ".repeat(start.saturating_sub(visible_width(&before)));
    let cell_padding_before = " ".repeat(column.saturating_sub(start));
    let cell_padding_after = " ".repeat(end.saturating_sub(column + 1));
    let target_style = format!(
        "{SCROLLBAR_CELL_RESET}{}",
        if preserve_target_background {
            get_active_background_ansi(&target_prefix)
        } else {
            String::new()
        }
    );
    *line = format!(
        "{before}{before_padding}{target_style}{cell_padding_before}{replacement}{cell_padding_after}{after}"
    );
}

/// The byte index of a row's last visible ASCII cell, if the row ends in one.
///
/// `None` means the tail is not a single printable ASCII byte - a wide character or a control code -
/// so the caller has to walk the row instead.
fn last_ascii_cell(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let (codes_start, _) = ansi_code_run_before(line, line.len());
    let end = codes_start;
    if end == 0 {
        return None;
    }
    let byte = bytes[end - 1];
    (0x20..=0x7e).contains(&byte).then_some(end - 1)
}

/// Where a scroll view's scrollbar sits, or `None` when it is not drawn.
///
/// `include_hidden_auto` reports the geometry of an auto-hidden scrollbar too, which is what hit
/// testing needs: the column is still interactive while the transient glyphs are hidden.
pub fn get_scrollbar_geometry(
    box_: &LayoutBox,
    include_hidden_auto: bool,
) -> Option<ScrollbarGeometry> {
    let scroll_view = box_.scroll_view.as_ref()?;
    if box_.rect.width == 0 || box_.rect.height == 0 {
        return None;
    }

    let content_height = box_
        .children
        .first()
        .map(|child| child.rect.height)
        .or_else(|| box_.scroll_content_lines.as_ref().map(|lines| lines.len()))
        .unwrap_or(0);
    let track_height = box_.rect.height;
    let state = with_scroll_view(scroll_view, |view| {
        (
            view.scrollbar(),
            view.is_scrollbar_visible(),
            view.scroll_top(),
        )
    })?;
    let (mode, visible, scroll_top) = state;
    let can_reveal_hidden_auto =
        include_hidden_auto && mode == ScrollViewScrollbar::Auto && content_height > track_height;
    if !visible && !can_reveal_hidden_auto {
        return None;
    }

    let min_thumb_height = 2.min(track_height);
    let thumb_height = min_thumb_height.max(track_height.min(
        ((track_height as f64 * track_height as f64) / content_height as f64).round() as usize,
    ));
    let max_scroll_top = content_height.saturating_sub(track_height);
    let max_thumb_top = track_height - thumb_height;
    let thumb_offset = if max_scroll_top == 0 {
        0
    } else {
        ((scroll_top as f64 / max_scroll_top as f64) * max_thumb_top as f64).round() as usize
    };
    let column = box_.rect.x + box_.rect.width as isize - 1;
    if column < box_.clip.x || column >= box_.clip.x + box_.clip.width as isize {
        return None;
    }

    Some(ScrollbarGeometry {
        column,
        track_top: box_.rect.y,
        track_height,
        thumb_top: box_.rect.y + thumb_offset as isize,
        thumb_height,
        max_scroll_top,
    })
}

/// Paint a scroll view's track and thumb over the rows it occupies.
fn paint_scrollbar(box_: &LayoutBox, screen: &mut [String], total_width: usize) {
    let Some(geometry) = get_scrollbar_geometry(box_, false) else {
        return;
    };
    let Some(scroll_view) = box_.scroll_view.as_ref() else {
        return;
    };
    let Some((mode, active, track_style, thumb_style)) = with_scroll_view(scroll_view, |view| {
        (
            view.scrollbar(),
            view.is_scrollbar_active(),
            Rc::clone(view.scrollbar_track_style()),
            Rc::clone(view.scrollbar_thumb_style()),
        )
    }) else {
        return;
    };

    // The two glyphs are styled once: a track row must not re-run the painter and allocate again.
    let thumb_glyph = thumb_style(if active { "█" } else { "┃" });
    let track_glyph = track_style("│");

    for offset in 0..geometry.track_height {
        let row = geometry.track_top + offset as isize;
        if row < box_.clip.y
            || row >= box_.clip.y + box_.clip.height as isize
            || row < 0
            || row as usize >= screen.len()
        {
            continue;
        }
        let is_thumb =
            row >= geometry.thumb_top && row < geometry.thumb_top + geometry.thumb_height as isize;
        let replacement = if is_thumb { &thumb_glyph } else { &track_glyph };
        let index = row as usize;
        // Taken out so the row can be rewritten in place, then put back.
        let mut line = std::mem::take(&mut screen[index]);
        replace_scrollbar_cell(
            &mut line,
            geometry.column.max(0) as usize,
            total_width,
            replacement,
            mode != ScrollViewScrollbar::Always,
        );
        screen[index] = line;
    }
}

/// Remove leading OSC 133 A/B/C prompt markers from a line.
///
/// Shared with the renderers, which must drop them before printing: the terminal reads `133;A` as
/// a new shell prompt, which ends the program status reported over OSC 7501.
pub fn strip_osc133_zone_prefix(line: &str) -> String {
    let prefix_len = osc133_zone_prefix_len(line);
    line[prefix_len..].to_string()
}

/// Copy a row without its OSC 133 markers, leaving room for what painting appends to it.
///
/// A row is written with the segment reset on its end and may have a scrollbar glyph spliced into it,
/// so reserving that space here keeps those two steps from reallocating every row of every frame.
fn copy_row(source: &str) -> String {
    let mut row = String::with_capacity(
        source.len() + crate::composite::SEGMENT_RESET.len() + SCROLLBAR_CELL_HEADROOM,
    );
    row.push_str(&source[osc133_zone_prefix_len(source)..]);
    row
}

/// [`strip_osc133_zone_prefix`] without the copy, for a frame that owns its lines.
///
/// Almost every line has no marker at all, so the common case is a single prefix test.
pub fn strip_osc133_zone_prefix_in_place(line: &mut String) {
    let prefix_len = osc133_zone_prefix_len(line);
    if prefix_len > 0 {
        line.replace_range(..prefix_len, "");
    }
}

/// Length in bytes of the OSC 133 zone markers a line starts with.
fn osc133_zone_prefix_len(line: &str) -> usize {
    if !line.starts_with("\x1b]133;") {
        return 0;
    }
    let mut rest = line;
    while let Some(tail) = rest.strip_prefix("\x1b]133;") {
        let mut chars = tail.chars();
        match chars.next() {
            Some('A') | Some('B') | Some('C') => {}
            _ => break,
        }
        let terminator = chars.as_str();
        if let Some(after) = terminator.strip_prefix('\x07') {
            rest = after;
        } else if let Some(after) = terminator.strip_prefix("\x1b\\") {
            rest = after;
        } else {
            break;
        }
    }
    line.len() - rest.len()
}

/// Lay out and paint one frame.
///
/// `reusable` is an earlier frame's cache; pass it only when no component changed since that frame,
/// so a scroll-only frame costs the viewport rather than the whole document.
pub fn render_layout_frame(
    root: &SharedComponent,
    width: usize,
    height: usize,
    reusable: Option<&LayoutRenderCache>,
) -> LayoutFrame {
    let safe_width = width.max(1);
    let safe_height = height.max(1);
    let mut context = LayoutContext {
        viewport: LayoutViewport {
            width: safe_width,
            height: safe_height,
        },
        render_cache: LayoutRenderCache::new(),
        reusable,
        primary_scroll_view: None,
    };
    let root_box = layout_component(
        &mut context,
        root,
        0,
        0,
        safe_width,
        Some(safe_height),
        LayoutRect {
            x: 0,
            y: 0,
            width: safe_width,
            height: safe_height,
        },
    );
    let mut lines = vec![String::new(); safe_height];
    paint_box(&root_box, &mut lines, safe_width);
    LayoutFrame {
        root: root_box,
        width: safe_width,
        height: safe_height,
        lines,
        primary_scroll_view: context.primary_scroll_view,
        render_cache: context.render_cache,
    }
}

/// Boxes under a point, deepest last-painted first.
pub fn boxes_at(frame: &LayoutFrame, x: isize, y: isize) -> Vec<&LayoutBox> {
    let mut result: Vec<(&LayoutBox, u32, usize)> = Vec::new();
    fn visit<'a>(
        box_: &'a LayoutBox,
        x: isize,
        y: isize,
        depth: usize,
        out: &mut Vec<(&'a LayoutBox, u32, usize)>,
    ) {
        if !box_.clip.contains(x, y) {
            return;
        }
        out.push((box_, box_.layer, depth));
        for child in &box_.children {
            visit(child, x, y, depth + 1, out);
        }
    }
    visit(&frame.root, x, y, 0, &mut result);
    result.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));
    result.into_iter().map(|(box_, _, _)| box_).collect()
}

/// The box belonging to a scroll view.
pub fn get_scroll_view_box<'a>(
    frame: &'a LayoutFrame,
    scroll_view: &SharedComponent,
) -> Option<&'a LayoutBox> {
    fn visit<'a>(box_: &'a LayoutBox, scroll_view: &SharedComponent) -> Option<&'a LayoutBox> {
        if box_
            .scroll_view
            .as_ref()
            .is_some_and(|view| Rc::ptr_eq(view, scroll_view))
        {
            return Some(box_);
        }
        for child in &box_.children {
            if let Some(found) = visit(child, scroll_view) {
                return Some(found);
            }
        }
        None
    }
    visit(&frame.root, scroll_view)
}

/// Scroll views under a point, innermost first.
pub fn get_scroll_views_at(frame: &LayoutFrame, x: isize, y: isize) -> Vec<SharedComponent> {
    let mut result: Vec<(SharedComponent, usize)> = Vec::new();
    fn visit(
        box_: &LayoutBox,
        x: isize,
        y: isize,
        depth: usize,
        out: &mut Vec<(SharedComponent, usize)>,
    ) {
        if !box_.clip.contains(x, y) {
            return;
        }
        if let Some(scroll_view) = &box_.scroll_view {
            if box_.rect.contains(x, y) {
                out.push((Rc::clone(scroll_view), depth));
            }
        }
        for child in &box_.children {
            visit(child, x, y, depth + 1, out);
        }
    }
    visit(&frame.root, x, y, 0, &mut result);
    result.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    result.into_iter().map(|(view, _)| view).collect()
}

/// Re-export the cell-range helper the scrollbar painter needs, so callers of this module do not
/// have to reach into `transform`.
pub fn grapheme_width_of(segment: &str) -> usize {
    crate::width::grapheme_width(segment)
}

/// Number of grapheme clusters in a line's visible text, ignoring escapes.
pub fn visible_clusters(line: &str) -> usize {
    graphemes(&crate::ansi::strip_terminal_sequences(line)).len()
}

/// Slice a line to a column range, used by the scrollbar painter.
pub fn slice_columns(line: &str, start: usize, length: usize) -> String {
    slice_by_column(line, start, length, true)
}

/// Shared, interior-mutable wrapper used where a component must be handed to the layout walker.
pub type LayoutComponent = Rc<RefCell<dyn Component>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rects_intersect_and_report_containment() {
        let a = LayoutRect {
            x: 0,
            y: 0,
            width: 10,
            height: 5,
        };
        let b = LayoutRect {
            x: 5,
            y: 3,
            width: 10,
            height: 5,
        };
        let overlap = a.intersect(&b);
        assert_eq!(overlap.x, 5);
        assert_eq!(overlap.y, 3);
        assert_eq!(overlap.width, 5);
        assert_eq!(overlap.height, 2);
        assert!(a.contains(9, 4));
        assert!(!a.contains(10, 4));
    }

    #[test]
    fn disjoint_rects_intersect_to_empty() {
        let a = LayoutRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        let b = LayoutRect {
            x: 5,
            y: 5,
            width: 2,
            height: 2,
        };
        assert_eq!(a.intersect(&b).width, 0);
        assert_eq!(a.intersect(&b).height, 0);
    }

    #[test]
    fn osc133_markers_are_stripped() {
        assert_eq!(strip_osc133_zone_prefix("\x1b]133;A\x07hello"), "hello");
        assert_eq!(
            strip_osc133_zone_prefix("\x1b]133;A\x07\x1b]133;B\x07hi"),
            "hi"
        );
        assert_eq!(strip_osc133_zone_prefix("plain"), "plain");
        // A marker-like prefix that is not a zone marker is left alone.
        assert_eq!(
            strip_osc133_zone_prefix("\x1b]133;Z\x07x"),
            "\x1b]133;Z\x07x"
        );
    }
}
