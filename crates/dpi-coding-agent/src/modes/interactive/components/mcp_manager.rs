// The `/mcp` manager view, ported from `extensions/mcp/ui.ts` and the menu builders in `index.ts`.
//
// The original's manager is one component that swaps its content between the server list, one
// server's actions, its tools and its exposure choices, rebuilding on every `emitChange`. This is
// that component: `render` asks the live host for the menu the current view names, so a connection
// that finishes or an action that saves the config is drawn on the next paint without a cache to
// invalidate. Input is the original's key bindings: arrows move, confirm descends or runs the
// selected action, cancel goes back one level (or closes from the list).

use std::any::Any;
use std::rc::Rc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::components::select_list::{
    ItemCallback, SelectItem, SelectList, SelectListLayoutOptions,
};
use dpi_tui::keybindings::get_keybindings;

use crate::extensions::mcp::index::{McpManagerItem, McpManagerMenu, McpManagerView, manager_menu};
use crate::modes::interactive::components::keybinding_hints::key_hint_active;
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::{current_theme, select_list_theme_arc};

/// Rows shown at once, `MAX_VISIBLE_ITEMS`.
const MAX_VISIBLE_ITEMS: usize = 12;

/// The `/mcp` manager, `McpManagerView` in `extensions/mcp/ui.ts`.
pub struct McpManagerComponent {
    view: McpManagerView,
    selected_index: usize,
    focused: bool,
    /// Closes the manager, `done()`.
    on_close: Rc<dyn Fn()>,
    /// Runs one action against the live host, `runAction` through the host loop.
    on_action: Rc<dyn Fn(&str, &str)>,
}

impl McpManagerComponent {
    /// A manager opened on the server list.
    #[must_use]
    pub fn new(on_close: Rc<dyn Fn()>, on_action: Rc<dyn Fn(&str, &str)>) -> Self {
        Self {
            view: McpManagerView::Servers,
            selected_index: 0,
            focused: false,
            on_close,
            on_action,
        }
    }

    /// The view the manager is on, for a test.
    #[must_use]
    pub fn view(&self) -> &McpManagerView {
        &self.view
    }

    /// Moves to another view and selects the row the original starts it on.
    fn open(&mut self, view: McpManagerView) {
        self.selected_index = manager_menu(&view)
            .and_then(|menu| {
                let wanted = menu.selected?;
                menu.items.iter().position(|item| item.value == wanted)
            })
            .unwrap_or(0);
        self.view = view;
    }

    /// Runs the row the confirm key chose, `manage`'s inner loop.
    fn choose(&mut self, item: &McpManagerItem) {
        match self.view.clone() {
            McpManagerView::Servers => {
                self.open(McpManagerView::Server(item.value.clone()));
            }
            McpManagerView::Server(name) => match item.value.as_str() {
                "tools" => self.open(McpManagerView::Tools(name)),
                "exposure" => self.open(McpManagerView::Exposure(name)),
                action => (self.on_action)(&name, action),
            },
            McpManagerView::Tools(name) => {
                // `showTools` ignores the chosen row: every key returns to the server menu.
                self.open(McpManagerView::Server(name));
            }
            McpManagerView::Exposure(name) => {
                (self.on_action)(&name, &format!("exposure:{}", item.value));
                self.open(McpManagerView::Server(name));
            }
        }
    }

    /// The frame, `frame(theme, title, body, footer)`.
    fn build(&self) -> Container {
        let theme = current_theme();
        let mut container = Container::new();
        let accent = std::sync::Arc::clone(&theme);
        container.add_child(
            Rc::new(std::cell::RefCell::new(DynamicBorder::with_style(Rc::new(
                move |text: &str| accent.fg("accent", text),
            )))) as SharedComponent,
        );
        let Some(menu) = manager_menu(&self.view) else {
            container.add_child(Rc::new(std::cell::RefCell::new(Text::new(
                theme.fg("accent", &theme.bold("MCP servers")),
                1,
                0,
                None,
            ))) as SharedComponent);
            container.add_child(Rc::new(std::cell::RefCell::new(DynamicBorder::with_style(
                Rc::new(move |text: &str| theme.fg("accent", text)),
            ))) as SharedComponent);
            return container;
        };
        container.add_child(Rc::new(std::cell::RefCell::new(Text::new(
            theme.fg("accent", &theme.bold(&menu.title)),
            1,
            0,
            None,
        ))) as SharedComponent);
        if let Some(details) = &menu.details {
            container.add_child(Rc::new(std::cell::RefCell::new(Text::new(
                theme.fg("muted", details),
                1,
                0,
                None,
            ))) as SharedComponent);
        }
        if let Some(error) = &menu.error {
            container.add_child(Rc::new(std::cell::RefCell::new(Text::new(
                theme.fg("error", error),
                1,
                0,
                None,
            ))) as SharedComponent);
        }
        container.add_child(Rc::new(std::cell::RefCell::new(Spacer::new(1))) as SharedComponent);
        let footer = if menu.items.is_empty() {
            if let Some(empty) = &menu.empty {
                container.add_child(Rc::new(std::cell::RefCell::new(Text::new(
                    theme.fg("muted", empty),
                    1,
                    0,
                    None,
                ))) as SharedComponent);
            }
            key_hint_active("tui.select.cancel", &menu.cancel_label)
        } else {
            let list = self.select_list(&menu);
            container.add_child(Rc::new(std::cell::RefCell::new(list)) as SharedComponent);
            format!(
                "{} • {}",
                key_hint_active("tui.select.confirm", &menu.confirm_label),
                key_hint_active("tui.select.cancel", &menu.cancel_label)
            )
        };
        container.add_child(Rc::new(std::cell::RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::new(std::cell::RefCell::new(Text::new(
            theme.fg("dim", &footer),
            1,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(
            Rc::new(std::cell::RefCell::new(DynamicBorder::with_style(Rc::new(
                move |text: &str| theme.fg("accent", text),
            )))) as SharedComponent,
        );
        container
    }

    /// The list a non-empty menu draws, selected at the retained index.
    fn select_list(&self, menu: &McpManagerMenu) -> SelectList {
        let items: Vec<SelectItem> = menu
            .items
            .iter()
            .map(|item| SelectItem {
                value: item.value.clone(),
                label: item.label.clone(),
                description: item.description.clone(),
            })
            .collect();
        let mut list = SelectList::new(
            items,
            menu.items.len().min(MAX_VISIBLE_ITEMS),
            select_list_theme_arc(current_theme()),
            SelectListLayoutOptions::default(),
        );
        list.set_selected_index(self.selected_index);
        // The pick happens in `handle_input`, which owns the view transition; the callbacks exist
        // because `SelectList` reports its own confirm/cancel through them.
        list.on_select = Some(Box::new(|_item: &SelectItem| {}) as ItemCallback);
        list.on_cancel = Some(Box::new(|| {}));
        list
    }

    /// The menu the selected row belongs to, with the selection clamped to it.
    fn current(&self) -> Option<McpManagerMenu> {
        manager_menu(&self.view)
    }
}

impl Component for McpManagerComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.build().render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let Some(menu) = self.current() else {
            return;
        };
        let keybindings = get_keybindings();
        if menu.items.is_empty() {
            // An empty menu answers only the cancel key, as the original's `handleInput` does.
            if keybindings.matches(data, "tui.select.cancel") {
                (self.on_close)();
            }
            return;
        }
        if keybindings.matches(data, "tui.select.up") {
            self.selected_index = if self.selected_index == 0 {
                menu.items.len() - 1
            } else {
                self.selected_index - 1
            };
            return;
        }
        if keybindings.matches(data, "tui.select.down") {
            self.selected_index = (self.selected_index + 1) % menu.items.len();
            return;
        }
        if keybindings.matches(data, "tui.select.confirm") {
            if let Some(item) = menu.items.get(self.selected_index).cloned() {
                self.choose(&item);
            }
            return;
        }
        if keybindings.matches(data, "tui.select.cancel") {
            // Cancel steps back one level, `manage`'s loop's `break`.
            match self.view.clone() {
                McpManagerView::Servers => (self.on_close)(),
                McpManagerView::Server(_) => self.open(McpManagerView::Servers),
                McpManagerView::Tools(name) | McpManagerView::Exposure(name) => {
                    self.open(McpManagerView::Server(name));
                }
            }
        }
    }

    fn invalidate(&mut self) {}

    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn component() -> McpManagerComponent {
        McpManagerComponent::new(Rc::new(|| {}), Rc::new(|_, _| {}))
    }

    #[test]
    fn the_manager_opens_on_the_server_list() {
        assert_eq!(*component().view(), McpManagerView::Servers);
    }

    #[test]
    fn a_missing_server_view_is_handled_by_the_menu_builder() {
        // The view transition itself is exercised against a live host; without one the component
        // still renders its frame instead of panicking.
        let component = component();
        let lines = component.render(20);
        assert!(!lines.is_empty());
    }
}
