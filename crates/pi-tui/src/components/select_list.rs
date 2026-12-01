// A filterable command list with keyboard and mouse selection, ported from components/select-list.ts.
//
// Selection is an index into the filtered list, and the visible window is centred on it, so the
// list scrolls around the selection instead of keeping it at a fixed row. Wrapping on up/down is
// deliberate: these lists are short, and a wrap is faster than a long walk back.

use crate::component::{Component, MouseButton, MouseEvent, MouseEventType, MouseResult};
use crate::keybindings::{get_keybindings, get_select_page_index};
use crate::transform::truncate_to_width;
use crate::width::visible_width;

use super::style::Painter;
use std::any::Any;
use std::rc::Rc;

/// Fallback width of the label column when the layout specifies neither bound.
const DEFAULT_PRIMARY_COLUMN_WIDTH: usize = 32;
/// Gap kept between the label column and the description.
const PRIMARY_COLUMN_GAP: usize = 2;
/// A description narrower than this is dropped instead of being rendered as a stub.
const MIN_DESCRIPTION_WIDTH: usize = 10;

/// One selectable row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectItem {
    /// Value reported to callbacks.
    pub value: String,
    /// Text shown in the label column; falls back to `value` when empty.
    pub label: String,
    /// Optional text shown in the description column when the width allows.
    pub description: Option<String>,
}

/// Styling hooks for a [`SelectList`].
#[derive(Clone)]
pub struct SelectListTheme {
    /// Prefix painter kept for API parity; `render` draws the literal arrow.
    pub selected_prefix: Painter,
    /// Paints a whole selected row.
    pub selected_text: Painter,
    /// Paints the description column of an unselected row.
    pub description: Painter,
    /// Paints the `(n/m)` scroll indicator.
    pub scroll_info: Painter,
    /// Paints the "no matching commands" message.
    pub no_match: Painter,
}

/// Context passed to a custom label truncator.
pub struct TruncatePrimaryContext<'a> {
    /// The label the list would draw untruncated.
    pub text: &'a str,
    /// Cells the result may occupy.
    pub max_width: usize,
    /// Width of the whole label column.
    pub column_width: usize,
    /// The row being drawn.
    pub item: &'a SelectItem,
    /// Whether the row is the selection.
    pub is_selected: bool,
}

/// A custom label truncator, called with the cell budget and the row it belongs to.
pub type TruncatePrimaryFn = Rc<dyn Fn(&TruncatePrimaryContext<'_>) -> String>;

/// A selection callback, called with the affected item.
pub type ItemCallback = Box<dyn FnMut(&SelectItem)>;

/// Column-width bounds and an optional custom label truncator.
#[derive(Clone, Default)]
pub struct SelectListLayoutOptions {
    /// Lower bound of the label column, defaulting like the original to 32.
    pub min_primary_column_width: Option<usize>,
    /// Upper bound of the label column.
    pub max_primary_column_width: Option<usize>,
    /// Replaces the default `truncate_to_width` for labels.
    pub truncate_primary: Option<TruncatePrimaryFn>,
}

/// A list of [`SelectItem`]s with a movable selection.
pub struct SelectList {
    items: Vec<SelectItem>,
    filtered_items: Vec<SelectItem>,
    selected_index: usize,
    mouse_pressed_index: Option<usize>,
    max_visible: usize,
    theme: SelectListTheme,
    layout: SelectListLayoutOptions,
    /// Called with the item when the confirm binding or a click selects it.
    pub on_select: Option<ItemCallback>,
    /// Called when the cancel binding is pressed.
    pub on_cancel: Option<Box<dyn FnMut()>>,
    /// Called with the new item whenever the selection moves.
    pub on_selection_change: Option<ItemCallback>,
}

impl SelectList {
    /// A list showing at most `max_visible` rows.
    pub fn new(
        items: Vec<SelectItem>,
        max_visible: usize,
        theme: SelectListTheme,
        layout: SelectListLayoutOptions,
    ) -> Self {
        Self {
            filtered_items: items.clone(),
            items,
            selected_index: 0,
            mouse_pressed_index: None,
            max_visible,
            theme,
            layout,
            on_select: None,
            on_cancel: None,
            on_selection_change: None,
        }
    }

    /// Keep only items whose value starts with `filter`, case-insensitively.
    pub fn set_filter(&mut self, filter: &str) {
        let filter = filter.to_lowercase();
        self.filtered_items = self
            .items
            .iter()
            .filter(|item| item.value.to_lowercase().starts_with(&filter))
            .cloned()
            .collect();
        self.selected_index = 0;
    }

    /// Move the selection to `index`, clamped to the list.
    pub fn set_selected_index(&mut self, index: usize) {
        self.selected_index = index.min(self.filtered_items.len().saturating_sub(1));
    }

    /// The selected item, if the list is not empty.
    pub fn selected_item(&self) -> Option<&SelectItem> {
        self.filtered_items.get(self.selected_index)
    }

    /// The selected index.
    /// The layout options this list was built with.
    ///
    /// Exposed because the column bounds are a visible contract: a caller that sets them needs to confirm
    /// they reached the list rather than being silently dropped.
    #[must_use]
    pub fn layout(&self) -> &SelectListLayoutOptions {
        &self.layout
    }

    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    /// The items passing the current filter.
    pub fn filtered_items(&self) -> &[SelectItem] {
        &self.filtered_items
    }

    /// The rows to draw and the index range of the selection window.
    fn visible_range(&self) -> (usize, usize) {
        let length = self.filtered_items.len();
        if length == 0 {
            return (0, 0);
        }
        let centred = self.selected_index as isize - (self.max_visible / 2) as isize;
        let latest = length as isize - self.max_visible as isize;
        let start = centred.min(latest).max(0) as usize;
        (start, (start + self.max_visible).min(length))
    }

    fn notify_selection_change(&mut self) {
        let Some(item) = self.filtered_items.get(self.selected_index) else {
            return;
        };
        if let Some(on_change) = self.on_selection_change.as_mut() {
            on_change(item);
        }
    }

    fn primary_column_bounds(&self) -> (usize, usize) {
        let raw_min = self
            .layout
            .min_primary_column_width
            .or(self.layout.max_primary_column_width)
            .unwrap_or(DEFAULT_PRIMARY_COLUMN_WIDTH);
        let raw_max = self
            .layout
            .max_primary_column_width
            .or(self.layout.min_primary_column_width)
            .unwrap_or(DEFAULT_PRIMARY_COLUMN_WIDTH);
        (raw_min.min(raw_max).max(1), raw_min.max(raw_max).max(1))
    }

    fn primary_column_width(&self) -> usize {
        let (min, max) = self.primary_column_bounds();
        let widest = self
            .filtered_items
            .iter()
            .map(|item| visible_width(&display_value(item)) + PRIMARY_COLUMN_GAP)
            .max()
            .unwrap_or(0);
        widest.clamp(min, max)
    }

    fn truncate_primary(
        &self,
        item: &SelectItem,
        is_selected: bool,
        max_width: usize,
        column_width: usize,
    ) -> String {
        let text = display_value(item);
        let truncated = match &self.layout.truncate_primary {
            Some(truncate) => truncate(&TruncatePrimaryContext {
                text: &text,
                max_width,
                column_width,
                item,
                is_selected,
            }),
            None => truncate_to_width(&text, max_width, "", false),
        };
        truncate_to_width(&truncated, max_width, "", false)
    }

    fn render_item(
        &self,
        item: &SelectItem,
        is_selected: bool,
        width: usize,
        description: Option<&str>,
        primary_column_width: usize,
    ) -> String {
        let prefix = if is_selected { "→ " } else { "  " };
        let prefix_width = visible_width(prefix);

        if let Some(description) = description {
            if width > 40 {
                let effective =
                    primary_column_width.clamp(1, width.saturating_sub(prefix_width + 4).max(1));
                let max_primary = effective.saturating_sub(PRIMARY_COLUMN_GAP).max(1);
                let truncated = self.truncate_primary(item, is_selected, max_primary, effective);
                let truncated_width = visible_width(&truncated);
                let spacing = " ".repeat(effective.saturating_sub(truncated_width).max(1));
                let description_start = prefix_width + truncated_width + spacing.len();
                let remaining = (width as isize - description_start as isize - 2).max(0) as usize;

                if remaining > MIN_DESCRIPTION_WIDTH {
                    let description = truncate_to_width(description, remaining, "", false);
                    if is_selected {
                        return (self.theme.selected_text)(&format!(
                            "{prefix}{truncated}{spacing}{description}"
                        ));
                    }
                    let description_text =
                        (self.theme.description)(&format!("{spacing}{description}"));
                    return format!("{prefix}{truncated}{description_text}");
                }
            }
        }

        let max_width = (width as isize - prefix_width as isize - 2).max(0) as usize;
        let truncated = self.truncate_primary(item, is_selected, max_width, max_width);
        if is_selected {
            return (self.theme.selected_text)(&format!("{prefix}{truncated}"));
        }
        format!("{prefix}{truncated}")
    }
}

impl Component for SelectList {
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();

        if self.filtered_items.is_empty() {
            lines.push((self.theme.no_match)("  No matching commands"));
            return lines;
        }

        let primary_column_width = self.primary_column_width();
        let (start, end) = self.visible_range();

        for index in start..end {
            let Some(item) = self.filtered_items.get(index) else {
                continue;
            };
            let is_selected = index == self.selected_index;
            let description = item
                .description
                .as_deref()
                .filter(|text| !text.is_empty())
                .map(normalize_to_single_line);
            lines.push(self.render_item(
                item,
                is_selected,
                width,
                description.as_deref(),
                primary_column_width,
            ));
        }

        if start > 0 || end < self.filtered_items.len() {
            let scroll_text = format!(
                "  ({}/{})",
                self.selected_index + 1,
                self.filtered_items.len()
            );
            lines.push((self.theme.scroll_info)(&truncate_to_width(
                &scroll_text,
                width.saturating_sub(2),
                "",
                false,
            )));
        }

        lines
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        let page_index = get_select_page_index(
            &kb,
            data,
            self.selected_index,
            self.filtered_items.len(),
            self.max_visible,
        );

        if kb.matches(data, "tui.select.up") {
            // The original lets the index go to -1 on an empty list, which every reader treats as
            // "nothing selected"; an empty list has nothing to move, so the port simply stops.
            if self.filtered_items.is_empty() {
                return;
            }
            self.selected_index = if self.selected_index == 0 {
                self.filtered_items.len() - 1
            } else {
                self.selected_index - 1
            };
            self.notify_selection_change();
        } else if kb.matches(data, "tui.select.down") {
            if self.filtered_items.is_empty() {
                return;
            }
            self.selected_index = if self.selected_index == self.filtered_items.len() - 1 {
                0
            } else {
                self.selected_index + 1
            };
            self.notify_selection_change();
        } else if let Some(page_index) = page_index {
            if self.filtered_items.is_empty() || page_index == self.selected_index {
                return;
            }
            self.selected_index = page_index;
            self.notify_selection_change();
        } else if kb.matches(data, "tui.select.confirm") {
            if let Some(item) = self.filtered_items.get(self.selected_index).cloned() {
                if let Some(on_select) = self.on_select.as_mut() {
                    on_select(&item);
                }
            }
        } else if kb.matches(data, "tui.select.cancel") {
            if let Some(on_cancel) = self.on_cancel.as_mut() {
                on_cancel();
            }
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        if self.filtered_items.is_empty() {
            return MouseResult::ignored();
        }

        if event.kind == MouseEventType::Wheel {
            if let Some(delta) = event.wheel_delta.filter(|delta| *delta != 0) {
                let step = if delta < 0 { -1 } else { 1 };
                let previous = self.selected_index;
                let moved = self.selected_index as isize + step;
                self.selected_index =
                    moved.clamp(0, self.filtered_items.len() as isize - 1) as usize;
                if self.selected_index != previous {
                    self.notify_selection_change();
                }
                return MouseResult {
                    handled: true,
                    changed: self.selected_index != previous,
                    ..MouseResult::default()
                };
            }
        }

        // Hover must not move the selection: the visible window is centred on it.
        if event.button != MouseButton::Left
            || !matches!(event.kind, MouseEventType::Press | MouseEventType::Click)
        {
            return MouseResult::ignored();
        }

        let (start, end) = self.visible_range();
        let item_index = start as isize + event.y;
        if item_index < start as isize || item_index >= end as isize {
            return MouseResult::ignored();
        }
        let item_index = item_index as usize;

        if event.kind == MouseEventType::Press {
            self.mouse_pressed_index = Some(item_index);
            if self.selected_index != item_index {
                self.selected_index = item_index;
                self.notify_selection_change();
            }
            return MouseResult::handled_with_focus();
        }

        let clicked_index = self.mouse_pressed_index.unwrap_or(item_index);
        self.mouse_pressed_index = None;
        let changed = self.selected_index != clicked_index;
        self.selected_index = clicked_index;
        if changed {
            self.notify_selection_change();
        }
        if let Some(item) = self.filtered_items.get(self.selected_index).cloned() {
            if let Some(on_select) = self.on_select.as_mut() {
                on_select(&item);
            }
        }
        // The original returns bare `{ handled: true }`: a click activates but does not ask for a
        // repaint, because the selection handler did.
        MouseResult {
            handled: true,
            changed: false,
            ..MouseResult::default()
        }
    }

    fn captures_viewport_input(&self) -> bool {
        true
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// The label column text: the label, or the value when the label is empty.
fn display_value(item: &SelectItem) -> String {
    if item.label.is_empty() {
        item.value.clone()
    } else {
        item.label.clone()
    }
}

/// Collapse every run of line breaks into one space and trim the result.
fn normalize_to_single_line(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut in_break = false;
    for ch in text.chars() {
        if ch == '\r' || ch == '\n' {
            if !in_break {
                result.push(' ');
                in_break = true;
            }
        } else {
            in_break = false;
            result.push(ch);
        }
    }
    result.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn theme() -> SelectListTheme {
        let identity: Rc<dyn Fn(&str) -> String> = Rc::new(|text| text.to_string());
        SelectListTheme {
            selected_prefix: Rc::clone(&identity),
            selected_text: identity.clone(),
            description: identity.clone(),
            scroll_info: identity.clone(),
            no_match: identity,
        }
    }

    fn items(count: usize) -> Vec<SelectItem> {
        (0..count)
            .map(|index| SelectItem {
                value: format!("v{index}"),
                label: format!("Item {index}"),
                description: None,
            })
            .collect()
    }

    fn list(count: usize, max_visible: usize) -> SelectList {
        SelectList::new(
            items(count),
            max_visible,
            theme(),
            SelectListLayoutOptions::default(),
        )
    }

    #[test]
    fn down_wraps_to_the_top_and_up_wraps_to_the_bottom() {
        let mut list = list(3, 3);
        list.handle_input("\x1b[B");
        assert_eq!(list.selected_index(), 1);
        list.handle_input("\x1b[B");
        list.handle_input("\x1b[B");
        assert_eq!(list.selected_index(), 0);
        list.handle_input("\x1b[A");
        assert_eq!(list.selected_index(), 2);
    }

    #[test]
    fn page_down_moves_by_a_page_and_clamps() {
        let mut list = list(10, 4);
        list.handle_input("\x1b[6~");
        assert_eq!(list.selected_index(), 4);
        list.handle_input("\x1b[6~");
        list.handle_input("\x1b[6~");
        assert_eq!(list.selected_index(), 9);
    }

    #[test]
    fn empty_list_ignores_navigation() {
        let mut list = list(0, 4);
        list.handle_input("\x1b[B");
        assert_eq!(list.selected_index(), 0);
        assert_eq!(list.render(20), vec!["  No matching commands".to_string()]);
    }

    #[test]
    fn filter_resets_the_selection() {
        let mut list = list(5, 5);
        list.handle_input("\x1b[B");
        list.set_filter("v3");
        assert_eq!(list.filtered_items().len(), 1);
        assert_eq!(list.selected_index(), 0);
    }

    #[test]
    fn visible_window_follows_the_selection() {
        let mut list = list(10, 4);
        list.set_selected_index(6);
        let lines = list.render(20);
        // Four items plus the scroll indicator.
        assert_eq!(lines.len(), 5);
        assert!(lines[0].starts_with("  Item 4"), "{:?}", lines[0]);
        assert_eq!(lines[4], "  (7/10)");
    }
}
