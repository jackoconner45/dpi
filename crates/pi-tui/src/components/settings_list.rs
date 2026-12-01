// A settings list with cycling values, optional search, and submenus, ported from
// components/settings-list.ts.
//
// Two mappings differ from the original because Rust has no shared mutable objects:
//
//   * Items are kept in one `items` vector and the filtered list holds indices into it. The
//     original keeps two arrays of the same objects, so mutating `currentValue` through either list
//     is visible in both; indices preserve that without cloning items per filter.
//   * A submenu's `done` callback cannot capture the settings list (that would be a reference cycle
//     through the submenu component). It writes its result into a shared one-shot cell instead, and
//     the list reads that cell right after it delegated input to the submenu, which is the same
//     point in time at which the original's callback would have run.

use crate::component::{
    Component, MouseButton, MouseEvent, MouseEventType, MouseResult, SharedComponent,
};
use crate::fuzzy::fuzzy_filter;
use crate::keybindings::{get_keybindings, get_select_page_index};
use crate::transform::{truncate_to_width, wrap_text_with_ansi};
use crate::width::visible_width;
use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use super::input::{Input, InputOptions};
use super::style::{Painter, SelectionPainter};

/// What a submenu reports back when it closes.
#[derive(Debug, Clone, Default)]
pub struct SubmenuOutcome {
    /// Replacement for the setting's value; `None` leaves it unchanged.
    pub selected_value: Option<String>,
    /// Setting id to move the cursor to after closing.
    pub navigate_to: Option<String>,
}

/// The one-shot result cell a submenu writes into when it is done.
pub type SubmenuDone = Rc<RefCell<Option<SubmenuOutcome>>>;

/// Builds the component shown in place of the list while a setting's submenu is open.
pub type SubmenuFactory = Box<dyn FnMut(&str, SubmenuDone) -> SharedComponent>;

/// Called with the setting id and its new value when a row's value changes.
pub type ChangeCallback = Box<dyn FnMut(&str, &str)>;

/// One settings row.
pub struct SettingItem {
    /// Identifier reported to `on_change`.
    pub id: String,
    /// Label on the left.
    pub label: String,
    /// Text shown below the list while the row is selected.
    pub description: Option<String>,
    /// Value shown on the right.
    pub current_value: String,
    /// When non-empty, confirm cycles through these values.
    pub values: Option<Vec<String>>,
    /// When set, confirm opens this submenu instead of cycling.
    pub submenu: Option<SubmenuFactory>,
}

/// Styling hooks for a [`SettingsList`].
#[derive(Clone)]
pub struct SettingsListTheme {
    /// Paints a row's label, told whether the row is selected.
    pub label: SelectionPainter,
    /// Paints a row's current value, told whether the row is selected.
    pub value: SelectionPainter,
    /// Paints the selected row's description.
    pub description: Painter,
    /// Prefix drawn in front of the selected row.
    pub cursor: String,
    /// Paints the key hint line and scroll indicator.
    pub hint: Painter,
}

/// Construction options for [`SettingsList`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SettingsListOptions {
    /// Show an input above the list and fuzzy-filter by it.
    pub enable_search: bool,
}

/// A focusable list of settings.
pub struct SettingsList {
    items: Vec<SettingItem>,
    /// Indices of `items` passing the search filter, in display order.
    filtered_indices: Vec<usize>,
    /// Every index, so the unfiltered list can be borrowed without building it per render.
    all_indices: Vec<usize>,
    theme: SettingsListTheme,
    selected_index: usize,
    mouse_pressed_index: Option<usize>,
    max_visible: usize,
    on_change: ChangeCallback,
    on_cancel: Box<dyn FnMut()>,
    search_input: Option<Input>,
    search_enabled: bool,
    submenu_component: Option<SharedComponent>,
    submenu_item_index: Option<usize>,
    submenu_done: Option<SubmenuDone>,
    navigate_after_close: Option<String>,
}

impl SettingsList {
    /// A list showing at most `max_visible` rows.
    pub fn new(
        items: Vec<SettingItem>,
        max_visible: usize,
        theme: SettingsListTheme,
        on_change: ChangeCallback,
        on_cancel: Box<dyn FnMut()>,
        options: SettingsListOptions,
    ) -> Self {
        let all_indices: Vec<usize> = (0..items.len()).collect();
        Self {
            filtered_indices: all_indices.clone(),
            all_indices,
            items,
            theme,
            selected_index: 0,
            mouse_pressed_index: None,
            max_visible,
            on_change,
            on_cancel,
            search_input: options
                .enable_search
                .then(|| Input::new(InputOptions::default())),
            search_enabled: options.enable_search,
            submenu_component: None,
            submenu_item_index: None,
            submenu_done: None,
            navigate_after_close: None,
        }
    }

    /// Replace the displayed value of a setting.
    pub fn update_value(&mut self, id: &str, new_value: impl Into<String>) {
        if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
            item.current_value = new_value.into();
        }
    }

    /// Move the selection to the row with `id`, if it is in the displayed list.
    pub fn select_item(&mut self, id: &str) {
        let position = self
            .display_indices()
            .iter()
            .position(|index| self.items[*index].id == id);
        if let Some(position) = position {
            self.selected_index = position;
        }
    }

    /// The selected row's id, as a convenience for hosts and tests.
    pub fn selected_id(&self) -> Option<&str> {
        let index = self.display_indices().get(self.selected_index)?;
        Some(&self.items[*index].id)
    }

    /// The mounted submenu component, while one is open.
    pub fn submenu(&self) -> Option<&SharedComponent> {
        self.submenu_component.as_ref()
    }

    fn display_indices(&self) -> &[usize] {
        if self.search_enabled {
            &self.filtered_indices
        } else {
            &self.all_indices
        }
    }

    fn visible_range(&self, length: usize) -> (usize, usize) {
        if length == 0 {
            return (0, 0);
        }
        let centred = self.selected_index as isize - (self.max_visible / 2) as isize;
        let latest = length as isize - self.max_visible as isize;
        let start = centred.min(latest).max(0) as usize;
        (start, (start + self.max_visible).min(length))
    }

    fn render_main_list(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();

        if let Some(input) = &self.search_input {
            lines.extend(input.render(width));
            lines.push(String::new());
        }

        if self.items.is_empty() {
            lines.push((self.theme.hint)("  No settings available"));
            if self.search_enabled {
                self.add_hint_line(&mut lines, width);
            }
            return lines;
        }

        let indices = self.display_indices();
        if indices.is_empty() {
            // The original calls `truncateToWidth` without an ellipsis argument here, so the
            // default "..." applies.
            lines.push(truncate_to_width(
                &(self.theme.hint)("  No matching settings"),
                width,
                "...",
                false,
            ));
            self.add_hint_line(&mut lines, width);
            return lines;
        }

        let (start, end) = self.visible_range(indices.len());

        let max_label_width = self
            .items
            .iter()
            .map(|item| visible_width(&item.label))
            .max()
            .unwrap_or(0)
            .min(36);

        for position in start..end {
            let Some(index) = indices.get(position) else {
                continue;
            };
            let item = &self.items[*index];
            let is_selected = position == self.selected_index;
            let prefix = if is_selected {
                self.theme.cursor.clone()
            } else {
                "  ".to_string()
            };
            let prefix_width = visible_width(&prefix);

            let label_padded = format!(
                "{}{}",
                item.label,
                " ".repeat(max_label_width.saturating_sub(visible_width(&item.label)))
            );
            let label_text = (self.theme.label)(&label_padded, is_selected);

            let separator = "  ";
            let used_width = prefix_width + max_label_width + visible_width(separator);
            let value_max_width = (width as isize - used_width as isize - 2).max(0) as usize;
            let value_text = (self.theme.value)(
                &truncate_to_width(&item.current_value, value_max_width, "", false),
                is_selected,
            );

            lines.push(truncate_to_width(
                &format!("{prefix}{label_text}{separator}{value_text}"),
                width,
                "...",
                false,
            ));
        }

        if start > 0 || end < indices.len() {
            let scroll_text = format!("  ({}/{})", self.selected_index + 1, indices.len());
            lines.push((self.theme.hint)(&truncate_to_width(
                &scroll_text,
                width.saturating_sub(2),
                "",
                false,
            )));
        }

        if let Some(index) = indices.get(self.selected_index) {
            if let Some(description) = self.items[*index].description.as_deref() {
                if !description.is_empty() {
                    lines.push(String::new());
                    // A width below four would be negative in the original; zero is the same
                    // request, since wrapping at zero cells is the narrowest it supports.
                    for line in wrap_text_with_ansi(description, width.saturating_sub(4)) {
                        lines.push((self.theme.description)(&format!("  {line}")));
                    }
                }
            }
        }

        self.add_hint_line(&mut lines, width);
        lines
    }

    fn add_hint_line(&self, lines: &mut Vec<String>, width: usize) {
        let kb = get_keybindings();
        let mut confirm: Vec<String> = kb
            .get_keys("tui.select.confirm")
            .iter()
            .map(|key| key.as_str().to_string())
            .collect();
        confirm.push("space".to_string());
        let cancel: Vec<String> = kb
            .get_keys("tui.select.cancel")
            .iter()
            .map(|key| key.as_str().to_string())
            .collect();
        let keys_hint = format!(
            "{} to change · {} to cancel",
            confirm.join("/"),
            cancel.join("/")
        );
        lines.push(String::new());
        let hint = if self.search_enabled {
            format!("  Type to search · {keys_hint}")
        } else {
            format!("  {keys_hint}")
        };
        lines.push(truncate_to_width(
            &(self.theme.hint)(&hint),
            width,
            "...",
            false,
        ));
    }

    fn activate_item(&mut self) {
        let Some(index) = self.display_indices().get(self.selected_index).copied() else {
            return;
        };

        let has_submenu = self.items[index].submenu.is_some();
        if has_submenu {
            self.submenu_item_index = Some(self.selected_index);
            let done: SubmenuDone = Rc::new(RefCell::new(None));
            let current_value = self.items[index].current_value.clone();
            let factory = self.items[index]
                .submenu
                .as_mut()
                .expect("has_submenu checked above");
            self.submenu_component = Some(factory(&current_value, Rc::clone(&done)));
            self.submenu_done = Some(done);
            return;
        }

        // The next value and the id are read before mutating so only one borrow of the item is
        // live at a time.
        let (next_value, id) = {
            let item = &self.items[index];
            let Some(values) = item.values.as_ref().filter(|values| !values.is_empty()) else {
                return;
            };
            let next = match values.iter().position(|value| *value == item.current_value) {
                Some(position) => (position + 1) % values.len(),
                // A value not in the list starts the cycle at its first entry.
                None => 0,
            };
            (values[next].clone(), item.id.clone())
        };
        self.items[index].current_value = next_value.clone();
        (self.on_change)(&id, &next_value);
    }

    /// Apply a result the submenu wrote, if it wrote one.
    fn poll_submenu(&mut self) {
        let Some(done) = self.submenu_done.as_ref() else {
            return;
        };
        let Some(outcome) = done.borrow_mut().take() else {
            return;
        };

        if let Some(value) = outcome.selected_value {
            if let Some(index) = self.submenu_item_index {
                if let Some(item) = self.items.get_mut(index) {
                    item.current_value = value.clone();
                    let id = item.id.clone();
                    (self.on_change)(&id, &value);
                }
            }
        }
        if let Some(target) = outcome.navigate_to {
            self.navigate_after_close = Some(target);
        }
        self.close_submenu();
    }

    fn close_submenu(&mut self) {
        self.submenu_component = None;
        self.submenu_done = None;
        if let Some(id) = self.navigate_after_close.take() {
            self.submenu_item_index = None;
            self.select_item(&id);
            // Open the target row's submenu automatically, as the original does.
            self.activate_item();
        } else if let Some(index) = self.submenu_item_index.take() {
            self.selected_index = index;
        }
    }

    fn apply_filter(&mut self, query: &str) {
        let items = &self.items;
        let filtered = fuzzy_filter(self.all_indices.clone(), query, |index| {
            items[*index].label.clone()
        });
        self.filtered_indices = filtered;
        self.selected_index = 0;
    }

    fn display_length(&self) -> usize {
        self.display_indices().len()
    }
}

impl Component for SettingsList {
    fn render(&self, width: usize) -> Vec<String> {
        if let Some(submenu) = &self.submenu_component {
            return submenu.borrow().render(width);
        }
        self.render_main_list(width)
    }

    fn handle_input(&mut self, data: &str) {
        // The submenu owns all input while it is open; its `done` cell is read right after, which
        // is where the original's synchronous callback would have closed it.
        if let Some(submenu) = self.submenu_component.as_ref() {
            submenu.borrow_mut().handle_input(data);
            self.poll_submenu();
            return;
        }

        let kb = get_keybindings();
        let display_length = self.display_length();
        let page_index = get_select_page_index(
            &kb,
            data,
            self.selected_index,
            display_length,
            self.max_visible,
        );

        let space_activates = data == " "
            && (!self.search_enabled
                || self
                    .search_input
                    .as_ref()
                    .is_none_or(|input| input.value().is_empty()));

        if kb.matches(data, "tui.select.up") {
            if display_length == 0 {
                return;
            }
            self.selected_index = if self.selected_index == 0 {
                display_length - 1
            } else {
                self.selected_index - 1
            };
        } else if kb.matches(data, "tui.select.down") {
            if display_length == 0 {
                return;
            }
            self.selected_index = if self.selected_index == display_length - 1 {
                0
            } else {
                self.selected_index + 1
            };
        } else if let Some(page_index) = page_index {
            if display_length == 0 {
                return;
            }
            self.selected_index = page_index;
        } else if kb.matches(data, "tui.select.confirm") || space_activates {
            self.activate_item();
        } else if kb.matches(data, "tui.select.cancel") {
            (self.on_cancel)();
        } else if self.search_enabled {
            // Cursor keys leave the query as it is and must not move the selection.
            if let Some(input) = self.search_input.as_mut() {
                let previous = input.value().to_string();
                input.process_input(data);
                let query = input.value().to_string();
                if query != previous {
                    self.apply_filter(&query);
                }
            }
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        if let Some(submenu) = self.submenu_component.as_ref() {
            let result = submenu.borrow_mut().handle_mouse(event);
            return result;
        }

        if self.search_enabled {
            if event.y == 0 {
                if let Some(input) = self.search_input.as_mut() {
                    return input.handle_mouse(event);
                }
                return MouseResult::ignored();
            }
            if event.y == 1 {
                return MouseResult::ignored();
            }
        }

        let display_length = self.display_length();
        if display_length == 0 {
            return MouseResult::ignored();
        }

        if event.kind == MouseEventType::Wheel {
            if let Some(delta) = event.wheel_delta.filter(|delta| *delta != 0) {
                let step = if delta < 0 { -1 } else { 1 };
                let previous = self.selected_index;
                self.selected_index = (self.selected_index as isize + step)
                    .clamp(0, display_length as isize - 1)
                    as usize;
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

        let row_offset = if self.search_enabled { 2 } else { 0 };
        let (start, end) = self.visible_range(display_length);
        let item_index = start as isize + event.y - row_offset;
        if item_index < start as isize || item_index >= end as isize {
            return MouseResult::ignored();
        }
        let item_index = item_index as usize;

        if event.kind == MouseEventType::Press {
            self.mouse_pressed_index = Some(item_index);
            self.selected_index = item_index;
            return MouseResult::handled_with_focus();
        }

        self.selected_index = self.mouse_pressed_index.unwrap_or(item_index);
        self.mouse_pressed_index = None;
        self.activate_item();
        // Bare `{ handled: true }`, as the original: activating an item already asked for its own frame.
        MouseResult {
            handled: true,
            changed: false,
            ..MouseResult::default()
        }
    }

    fn captures_viewport_input(&self) -> bool {
        true
    }

    fn invalidate(&mut self) {
        if let Some(submenu) = self.submenu_component.as_ref() {
            submenu.borrow_mut().invalidate();
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn theme() -> SettingsListTheme {
        let identity: SelectionPainter = Rc::new(|text, _| text.to_string());
        SettingsListTheme {
            label: Rc::clone(&identity),
            value: identity.clone(),
            description: Rc::new(|text| text.to_string()),
            cursor: "› ".to_string(),
            hint: Rc::new(|text| text.to_string()),
        }
    }

    fn setting(id: &str, values: Option<Vec<&str>>) -> SettingItem {
        SettingItem {
            id: id.to_string(),
            label: id.to_uppercase(),
            description: None,
            current_value: values
                .as_ref()
                .and_then(|values| values.first().copied())
                .unwrap_or("off")
                .to_string(),
            values: values.map(|values| values.into_iter().map(str::to_string).collect()),
            submenu: None,
        }
    }

    #[test]
    fn confirm_cycles_through_values_and_reports_the_change() {
        let changes = Rc::new(RefCell::new(Vec::new()));
        let list = {
            let changes = Rc::clone(&changes);
            SettingsList::new(
                vec![setting("theme", Some(vec!["dark", "light"]))],
                5,
                theme(),
                Box::new(move |id, value| {
                    changes
                        .borrow_mut()
                        .push((id.to_string(), value.to_string()))
                }),
                Box::new(|| {}),
                SettingsListOptions::default(),
            )
        };
        let mut list = list;
        list.handle_input("\r");
        list.handle_input("\r");
        assert_eq!(
            *changes.borrow(),
            vec![
                ("theme".to_string(), "light".to_string()),
                ("theme".to_string(), "dark".to_string())
            ]
        );
    }

    #[test]
    fn space_activates_like_confirm() {
        let mut list = SettingsList::new(
            vec![setting("model", Some(vec!["sonnet", "opus"]))],
            5,
            theme(),
            Box::new(|_, _| {}),
            Box::new(|| {}),
            SettingsListOptions::default(),
        );
        list.handle_input(" ");
        assert_eq!(list.items[0].current_value, "opus");
    }

    #[test]
    fn up_and_down_wrap() {
        let mut list = SettingsList::new(
            vec![setting("a", None), setting("b", None)],
            5,
            theme(),
            Box::new(|_, _| {}),
            Box::new(|| {}),
            SettingsListOptions::default(),
        );
        list.handle_input("\x1b[A");
        assert_eq!(list.selected_id(), Some("b"));
        list.handle_input("\x1b[B");
        assert_eq!(list.selected_id(), Some("a"));
    }

    #[test]
    fn search_filters_by_label_and_resets_the_selection() {
        let mut list = SettingsList::new(
            vec![
                setting("alpha", None),
                setting("beta", None),
                setting("gamma", None),
            ],
            5,
            theme(),
            Box::new(|_, _| {}),
            Box::new(|| {}),
            SettingsListOptions {
                enable_search: true,
            },
        );
        list.handle_input("\x1b[B");
        list.handle_input("ga");
        assert_eq!(list.selected_id(), Some("gamma"));
        let lines = list.render(40);
        assert!(lines.iter().any(|line| line.contains("GAMMA")), "{lines:?}");
        assert!(
            !lines.iter().any(|line| line.contains("ALPHA")),
            "{lines:?}"
        );
    }

    #[test]
    fn submenu_result_closes_and_applies_the_value() {
        let closed = Rc::new(Cell::new(false));
        let list = {
            let closed = Rc::clone(&closed);
            let mut item = setting("editor", None);
            item.submenu = Some(Box::new(move |_current, done| {
                let closed = Rc::clone(&closed);
                let component = crate::components::basic::Text::new("submenu", 0, 0, None);
                done.borrow_mut().replace(SubmenuOutcome {
                    selected_value: Some("vim".to_string()),
                    navigate_to: None,
                });
                closed.set(true);
                Rc::new(RefCell::new(component))
            }));
            SettingsList::new(
                vec![item],
                5,
                theme(),
                Box::new(|_, _| {}),
                Box::new(|| {}),
                SettingsListOptions::default(),
            )
        };
        let mut list = list;
        list.handle_input("\r");
        assert!(closed.get());
        list.handle_input("\x1b");
        assert!(list.submenu().is_none());
        assert_eq!(list.items[0].current_value, "vim");
    }
}
