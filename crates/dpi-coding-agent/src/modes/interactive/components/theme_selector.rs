// A theme selector: the list of available themes, with the current one marked.
//
// `theme-selector.ts` is 67 lines and three decisions:
//
//   * **The current theme is marked, not merely preselected.** The row carries `(current)` as its
//     description, so a user can see which one is active even after moving the selection away.
//   * **Selecting previews before it commits.** `onSelectionChange` fires on every move so the mode can
//     repaint in the highlighted theme; `onSelect` is the commit. That split is what makes browsing themes
//     feel immediate, and it is why this component takes two callbacks for one action.
//   * **The layout has both column bounds.** `minPrimaryColumnWidth: 12` keeps short names from being
//     squeezed by the description column, and `maxPrimaryColumnWidth: 32` keeps a long name from pushing
//     the description off the row.
//
// The selected index is set from the *full* list before any filtering, which is why it uses the index of
// the current theme rather than a value lookup: `SelectList` filters as the user types.

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::Container;
use dpi_tui::components::select_list::{
    ItemCallback, SelectItem, SelectList, SelectListLayoutOptions,
};

use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::{Theme, available_themes, select_list_theme};

/// The narrowest the label column may be, so a short name is not squeezed by its description.
const MIN_PRIMARY_COLUMN_WIDTH: usize = 12;
/// The widest the label column may be, so a long name does not push the description off the row.
const MAX_PRIMARY_COLUMN_WIDTH: usize = 32;

/// How many rows the list shows before scrolling.
const MAX_VISIBLE_ROWS: usize = 10;

/// What a theme selection reports.
pub struct ThemeSelectorCallbacks {
    /// Called when a row is confirmed.
    pub on_select: Box<dyn FnMut(&str)>,
    /// Called when the list is dismissed.
    pub on_cancel: Box<dyn FnMut()>,
    /// Called whenever the highlighted row changes, so the mode can preview it.
    pub on_preview: Box<dyn FnMut(&str)>,
}

/// The theme selector.
pub struct ThemeSelector {
    container: Container,
    select_list: std::rc::Rc<std::cell::RefCell<SelectList>>,
}

impl ThemeSelector {
    /// A selector over the available themes, with `current` marked and preselected.
    pub fn new(current: &str, theme: &'static Theme, callbacks: ThemeSelectorCallbacks) -> Self {
        let names = available_themes();
        let items: Vec<SelectItem> = names
            .iter()
            .map(|name| SelectItem {
                value: (*name).to_owned(),
                label: (*name).to_owned(),
                // The marker is a description rather than a label suffix so the name column stays the
                // width of the longest name alone.
                description: (*name == current).then(|| "(current)".to_owned()),
            })
            .collect();

        let mut select_list = SelectList::new(
            items,
            MAX_VISIBLE_ROWS,
            select_list_theme(theme),
            SelectListLayoutOptions {
                min_primary_column_width: Some(MIN_PRIMARY_COLUMN_WIDTH),
                max_primary_column_width: Some(MAX_PRIMARY_COLUMN_WIDTH),
                truncate_primary: None,
            },
        );
        // Preselect the current theme, by position in the unfiltered list.
        if let Some(index) = names.iter().position(|name| *name == current) {
            select_list.set_selected_index(index);
        }

        let mut on_select = callbacks.on_select;
        select_list.on_select =
            Some(Box::new(move |item: &SelectItem| on_select(&item.value)) as ItemCallback);
        let on_cancel = callbacks.on_cancel;
        // `Box<dyn FnMut()>` accepts the callback itself; wrapping it would add a second allocation.
        select_list.on_cancel = Some(on_cancel);
        let mut on_preview = callbacks.on_preview;
        select_list.on_selection_change =
            Some(Box::new(move |item: &SelectItem| on_preview(&item.value)) as ItemCallback);

        let select_list = std::rc::Rc::new(std::cell::RefCell::new(select_list));
        let mut container = Container::new();
        container.add_child(
            std::rc::Rc::new(std::cell::RefCell::new(DynamicBorder::new(theme))) as SharedComponent,
        );
        container.add_child(std::rc::Rc::clone(&select_list) as SharedComponent);
        container.add_child(
            std::rc::Rc::new(std::cell::RefCell::new(DynamicBorder::new(theme))) as SharedComponent,
        );
        Self {
            container,
            select_list,
        }
    }

    /// The list, for a caller that needs to move the selection or read it.
    #[must_use]
    pub fn select_list(&self) -> &std::rc::Rc<std::cell::RefCell<SelectList>> {
        &self.select_list
    }
}

impl Component for ThemeSelector {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn invalidate(&mut self) {
        self.container.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;

    fn theme_items(current: &str) -> Vec<SelectItem> {
        available_themes()
            .iter()
            .map(|name| SelectItem {
                value: (*name).to_owned(),
                label: (*name).to_owned(),
                description: (*name == current).then(|| "(current)".to_owned()),
            })
            .collect()
    }

    #[test]
    fn the_current_theme_is_the_only_one_marked() {
        let items = theme_items("dark");
        let marked: Vec<&str> = items
            .iter()
            .filter(|item| item.description.is_some())
            .map(|item| item.value.as_str())
            .collect();
        assert_eq!(marked, vec!["dark"]);
        assert_eq!(
            items
                .iter()
                .find(|i| i.value == "dark")
                .unwrap()
                .description
                .as_deref(),
            Some("(current)")
        );
    }

    #[test]
    fn an_unknown_current_theme_marks_nothing() {
        // A theme file can be deleted between sessions; the selector must still open.
        let items = theme_items("a-theme-that-does-not-exist");
        assert!(items.iter().all(|item| item.description.is_none()));
    }

    #[test]
    fn the_label_column_is_bounded_in_both_directions() {
        // The bounds are what keep a short name from being squeezed by its description and a long one from
        // pushing the description off the row. They must reach the list, not merely exist.
        let selector = ThemeSelector::new(
            "dark",
            default_theme(),
            ThemeSelectorCallbacks {
                on_select: Box::new(|_| {}),
                on_cancel: Box::new(|| {}),
                on_preview: Box::new(|_| {}),
            },
        );
        let layout = selector.select_list().borrow().layout().clone();
        assert_eq!(
            layout.min_primary_column_width,
            Some(MIN_PRIMARY_COLUMN_WIDTH)
        );
        assert_eq!(
            layout.max_primary_column_width,
            Some(MAX_PRIMARY_COLUMN_WIDTH)
        );
    }

    #[test]
    fn the_selector_preselects_the_current_theme() {
        let selector = ThemeSelector::new(
            "light",
            default_theme(),
            ThemeSelectorCallbacks {
                on_select: Box::new(|_| {}),
                on_cancel: Box::new(|| {}),
                on_preview: Box::new(|_| {}),
            },
        );
        let expected = available_themes()
            .iter()
            .position(|name| *name == "light")
            .expect("light is a builtin theme");
        assert_eq!(selector.select_list().borrow().selected_index(), expected);
    }

    #[test]
    fn the_selector_renders_between_two_borders() {
        let selector = ThemeSelector::new(
            "dark",
            default_theme(),
            ThemeSelectorCallbacks {
                on_select: Box::new(|_| {}),
                on_cancel: Box::new(|| {}),
                on_preview: Box::new(|_| {}),
            },
        );
        let lines = selector.render(60);
        assert!(lines.len() > 3, "the borders and at least one row");
        assert!(
            lines.iter().any(|line| line.contains("dark")),
            "a theme name is shown"
        );
    }
}
