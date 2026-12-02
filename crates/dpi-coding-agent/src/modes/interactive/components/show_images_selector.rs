// Show-images boolean selector, ported from
// `modes/interactive/components/show-images-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::Container;
use dpi_tui::components::select_list::{
    ItemCallback, SelectItem, SelectList, SelectListLayoutOptions,
};

use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::{current_theme, select_list_theme_arc};

const LAYOUT: SelectListLayoutOptions = SelectListLayoutOptions {
    min_primary_column_width: Some(12),
    max_primary_column_width: Some(32),
    truncate_primary: None,
};

/// Bordered Yes/No selector for inline terminal image display.
pub struct ShowImagesSelectorComponent {
    container: Container,
    select_list: Rc<RefCell<SelectList>>,
}

impl ShowImagesSelectorComponent {
    /// Creates a bordered boolean selector preselected to `current_value`.
    pub fn new(
        current_value: bool,
        mut on_select: Box<dyn FnMut(bool)>,
        on_cancel: Box<dyn FnMut()>,
    ) -> Self {
        let theme = current_theme();
        let items = vec![
            SelectItem {
                value: "yes".to_owned(),
                label: "Yes".to_owned(),
                description: Some("Show images inline in terminal".to_owned()),
            },
            SelectItem {
                value: "no".to_owned(),
                label: "No".to_owned(),
                description: Some("Show text placeholder instead".to_owned()),
            },
        ];
        let mut select_list = SelectList::new(
            items,
            5,
            select_list_theme_arc(std::sync::Arc::clone(&theme)),
            LAYOUT,
        );
        select_list.set_selected_index(usize::from(!current_value));
        select_list.on_select =
            Some(Box::new(move |item: &SelectItem| on_select(item.value == "yes")) as ItemCallback);
        select_list.on_cancel = Some(on_cancel);

        let select_list = Rc::new(RefCell::new(select_list));
        let mut container = Container::new();
        container.add_child(
            Rc::new(RefCell::new(DynamicBorder::themed(std::sync::Arc::clone(
                &theme,
            )))) as SharedComponent,
        );
        container.add_child(Rc::clone(&select_list) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(DynamicBorder::themed(theme))) as SharedComponent);
        Self {
            container,
            select_list,
        }
    }

    /// Underlying `SelectList` handle.
    #[must_use]
    pub fn select_list(&self) -> &Rc<RefCell<SelectList>> {
        &self.select_list
    }
}

impl Component for ShowImagesSelectorComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        self.select_list.borrow_mut().handle_input(data);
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
    fn preselects_current_value_and_confirms() {
        let picked = Rc::new(Cell::new(None));
        let capture = Rc::clone(&picked);
        let mut comp = ShowImagesSelectorComponent::new(
            false,
            Box::new(move |v| capture.set(Some(v))),
            Box::new(|| {}),
        );
        comp.handle_input("\r");
        assert_eq!(picked.get(), Some(false));
    }
}
