// Searchable thinking level selector, ported from
// `modes/interactive/components/thinking-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_ai_core::ModelThinkingLevel;
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::components::input::{Input, InputOptions};
use dpi_tui::components::select_list::{
    ItemCallback, SelectItem, SelectList, SelectListLayoutOptions,
};
use dpi_tui::fuzzy::fuzzy_filter;
use dpi_tui::keybindings::get_keybindings;

use crate::modes::interactive::components::keybinding_hints::key_display_text;
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::{current_theme, select_list_theme_arc};

const LAYOUT: SelectListLayoutOptions = SelectListLayoutOptions {
    min_primary_column_width: Some(12),
    max_primary_column_width: Some(32),
    truncate_primary: None,
};

fn level_name(level: ModelThinkingLevel) -> &'static str {
    match level {
        ModelThinkingLevel::Off => "off",
        ModelThinkingLevel::Minimal => "minimal",
        ModelThinkingLevel::Low => "low",
        ModelThinkingLevel::Medium => "medium",
        ModelThinkingLevel::High => "high",
        ModelThinkingLevel::Xhigh => "xhigh",
        ModelThinkingLevel::Max => "max",
    }
}

fn parse_level(name: &str) -> Option<ModelThinkingLevel> {
    match name {
        "off" => Some(ModelThinkingLevel::Off),
        "minimal" => Some(ModelThinkingLevel::Minimal),
        "low" => Some(ModelThinkingLevel::Low),
        "medium" => Some(ModelThinkingLevel::Medium),
        "high" => Some(ModelThinkingLevel::High),
        "xhigh" => Some(ModelThinkingLevel::Xhigh),
        "max" => Some(ModelThinkingLevel::Max),
        _ => None,
    }
}

fn level_description(level: ModelThinkingLevel) -> &'static str {
    match level {
        ModelThinkingLevel::Off => "No reasoning",
        ModelThinkingLevel::Minimal => "Very brief reasoning (~1k tokens)",
        ModelThinkingLevel::Low => "Light reasoning (~2k tokens)",
        ModelThinkingLevel::Medium => "Moderate reasoning (~8k tokens)",
        ModelThinkingLevel::High => "Deep reasoning (~16k tokens)",
        ModelThinkingLevel::Xhigh => "Extra-high reasoning (~32k tokens)",
        ModelThinkingLevel::Max => "Maximum reasoning",
    }
}

type ThinkingSelectCallback = Rc<RefCell<Box<dyn FnMut(ModelThinkingLevel)>>>;
type CancelCallback = Rc<RefCell<Box<dyn FnMut()>>>;

/// Interactive selector for changing the active/default thinking level.
pub struct ThinkingSelectorComponent {
    focused: bool,
    search_input: Rc<RefCell<Input>>,
    select_list: Rc<RefCell<SelectList>>,
    list_slot: Rc<RefCell<Container>>,
    all_items: Vec<SelectItem>,
    on_select: ThinkingSelectCallback,
    on_cancel: CancelCallback,
    on_select_as_default: Option<Box<dyn FnMut(ModelThinkingLevel)>>,
    container: Container,
}

impl ThinkingSelectorComponent {
    /// Creates a thinking-level selector preselected to `current_level`.
    pub fn new(
        current_level: ModelThinkingLevel,
        available_levels: &[ModelThinkingLevel],
        on_select: Box<dyn FnMut(ModelThinkingLevel)>,
        on_cancel: Box<dyn FnMut()>,
        on_select_as_default: Option<Box<dyn FnMut(ModelThinkingLevel)>>,
        default_thinking_level: Option<ModelThinkingLevel>,
    ) -> Self {
        let theme = current_theme();
        let all_items: Vec<SelectItem> = available_levels
            .iter()
            .map(|&level| {
                let name = level_name(level);
                let marker = if level == current_level { "✓ " } else { "  " };
                let desc = level_description(level);
                let description = if Some(level) == default_thinking_level {
                    format!("{desc} · default")
                } else {
                    desc.to_owned()
                };
                SelectItem {
                    value: name.to_owned(),
                    label: format!("{marker}{name}"),
                    description: Some(description),
                }
            })
            .collect();

        let on_select = Rc::new(RefCell::new(on_select));
        let on_cancel = Rc::new(RefCell::new(on_cancel));

        let mut container = Container::new();
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(
            Rc::new(RefCell::new(Text::new("Thinking Level", 0, 0, None))) as SharedComponent,
        );
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            format!(
                "{} cycles thinking levels in-session",
                key_display_text("app.thinking.cycle")
            ),
            0,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let search_input = Rc::new(RefCell::new(Input::new(InputOptions::default())));
        container.add_child(Rc::clone(&search_input) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let select_list = Rc::new(RefCell::new(Self::build_select_list(
            &all_items,
            Some(current_level),
            Rc::clone(&on_select),
            Rc::clone(&on_cancel),
        )));
        let list_slot = Rc::new(RefCell::new(Container::new()));
        list_slot
            .borrow_mut()
            .add_child(Rc::clone(&select_list) as SharedComponent);
        container.add_child(Rc::clone(&list_slot) as SharedComponent);

        {
            let list_for_submit = Rc::clone(&select_list);
            search_input.borrow_mut().on_submit = Some(Box::new(move |_| {
                list_for_submit.borrow_mut().handle_input("\r");
            }));
        }

        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        let hint_line = theme.fg(
            "dim",
            &format!(
                "  {} to select · {} to set as default · {} to cancel",
                key_display_text("tui.select.confirm"),
                key_display_text("app.thinking.save"),
                key_display_text("tui.select.cancel")
            ),
        );
        container
            .add_child(Rc::new(RefCell::new(Text::new(hint_line, 0, 0, None))) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        Self {
            focused: false,
            search_input,
            select_list,
            list_slot,
            all_items,
            on_select,
            on_cancel,
            on_select_as_default,
            container,
        }
    }

    fn build_select_list(
        items: &[SelectItem],
        preselect: Option<ModelThinkingLevel>,
        on_select: ThinkingSelectCallback,
        on_cancel: CancelCallback,
    ) -> SelectList {
        let mut list = SelectList::new(
            items.to_vec(),
            items.len().max(1),
            select_list_theme_arc(current_theme()),
            LAYOUT,
        );
        if let Some(level) = preselect {
            let name = level_name(level);
            if let Some(idx) = items.iter().position(|item| item.value == name) {
                list.set_selected_index(idx);
            }
        }
        list.on_select = Some(Box::new(move |item: &SelectItem| {
            if let Some(level) = parse_level(&item.value) {
                (on_select.borrow_mut())(level);
            }
        }) as ItemCallback);
        list.on_cancel = Some(Box::new(move || {
            (on_cancel.borrow_mut())();
        }));
        list
    }

    fn apply_filter(&mut self, query: &str) {
        let filtered = if query.is_empty() {
            self.all_items.clone()
        } else {
            fuzzy_filter(self.all_items.clone(), query, |item| {
                format!(
                    "{} {}",
                    item.value,
                    item.description.as_deref().unwrap_or("")
                )
            })
        };
        let preselect = self
            .select_list
            .borrow()
            .selected_item()
            .and_then(|item| parse_level(&item.value));
        let new_list = Rc::new(RefCell::new(Self::build_select_list(
            &filtered,
            preselect,
            Rc::clone(&self.on_select),
            Rc::clone(&self.on_cancel),
        )));
        self.select_list = Rc::clone(&new_list);
        let mut slot = self.list_slot.borrow_mut();
        slot.clear();
        slot.add_child(new_list as SharedComponent);
    }

    /// Underlying select list handle.
    #[must_use]
    pub fn select_list(&self) -> &Rc<RefCell<SelectList>> {
        &self.select_list
    }
}

impl Component for ThinkingSelectorComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if kb.matches(data, "app.thinking.save")
            && let Some(on_default) = self.on_select_as_default.as_mut()
            && let Some(item) = self.select_list.borrow().selected_item().cloned()
            && let Some(level) = parse_level(&item.value)
        {
            on_default(level);
            return;
        }

        let is_nav = kb.matches(data, "tui.select.up")
            || kb.matches(data, "tui.select.down")
            || kb.matches(data, "tui.select.confirm")
            || kb.matches(data, "tui.select.cancel");
        if is_nav {
            self.select_list.borrow_mut().handle_input(data);
            return;
        }

        let previous = self.search_input.borrow().value().to_owned();
        self.search_input.borrow_mut().handle_input(data);
        let next = self.search_input.borrow().value().to_owned();
        if next != previous {
            self.apply_filter(&next);
        }
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.search_input.borrow_mut().set_focused(focused);
    }

    fn invalidate(&mut self) {
        self.container.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn filters_levels_and_confirms_selection() {
        let chosen = Rc::new(Cell::new(None));
        let capture = Rc::clone(&chosen);
        let mut comp = ThinkingSelectorComponent::new(
            ModelThinkingLevel::Medium,
            &[
                ModelThinkingLevel::Off,
                ModelThinkingLevel::Low,
                ModelThinkingLevel::Medium,
                ModelThinkingLevel::High,
            ],
            Box::new(move |l| capture.set(Some(l))),
            Box::new(|| {}),
            None,
            Some(ModelThinkingLevel::High),
        );
        comp.handle_input("h");
        comp.handle_input("i");
        comp.handle_input("\r");
        assert_eq!(chosen.get(), Some(ModelThinkingLevel::High));
    }
}
