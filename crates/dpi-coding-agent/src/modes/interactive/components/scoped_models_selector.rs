// Scoped model enable/disable and ordering selector, ported from
// `modes/interactive/components/scoped-models-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use dpi_ai_core::model::Model;
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::components::input::{Input, InputOptions};
use dpi_tui::fuzzy::fuzzy_filter;
use dpi_tui::keybindings::{get_keybindings, get_select_page_index};
use dpi_tui::keys::{Key, matches_key};

use crate::modes::interactive::components::keybinding_hints::key_display_text;
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::model_search::{
    ModelSearchItem, get_distinct_model_name, get_model_search_text,
};
use crate::modes::interactive::theme::theme::current_theme;

/// Explicit ordered enabled list (`Some`) or all available models enabled (`None`).
pub type EnabledIds = Option<Vec<String>>;

fn is_enabled(enabled_ids: &EnabledIds, id: &str) -> bool {
    match enabled_ids {
        None => true,
        Some(ids) => ids.iter().any(|candidate| candidate == id),
    }
}

/// Collapses an explicit list back to `None` (= all enabled) when it covers every available model.
#[must_use]
pub fn normalize_enabled(result: Vec<String>, all_ids: &[String]) -> EnabledIds {
    if result.len() == all_ids.len() && result.iter().all(|id| all_ids.contains(id)) {
        None
    } else {
        Some(result)
    }
}

/// Toggles membership of `id` within the scoped list.
#[must_use]
pub fn toggle_enabled(enabled_ids: &EnabledIds, all_ids: &[String], id: &str) -> EnabledIds {
    match enabled_ids {
        None => Some(
            all_ids
                .iter()
                .filter(|model_id| model_id.as_str() != id)
                .cloned()
                .collect(),
        ),
        Some(ids) => {
            if let Some(index) = ids.iter().position(|candidate| candidate == id) {
                let mut next = ids.clone();
                next.remove(index);
                Some(next)
            } else {
                let mut next = ids.clone();
                next.push(id.to_owned());
                normalize_enabled(next, all_ids)
            }
        }
    }
}

/// Enables every id in `target_ids` (or all ids when `target_ids` is `None`).
#[must_use]
pub fn enable_all(
    enabled_ids: &EnabledIds,
    all_ids: &[String],
    target_ids: Option<&[String]>,
) -> EnabledIds {
    let Some(existing) = enabled_ids else {
        return None;
    };
    let targets = target_ids.unwrap_or(all_ids);
    let mut result = existing.clone();
    for id in targets {
        if !result.contains(id) {
            result.push(id.clone());
        }
    }
    normalize_enabled(result, all_ids)
}

/// Clears `target_ids` (or everything when `target_ids` is `None`).
#[must_use]
pub fn clear_all(
    enabled_ids: &EnabledIds,
    all_ids: &[String],
    target_ids: Option<&[String]>,
) -> EnabledIds {
    match enabled_ids {
        None => match target_ids {
            Some(targets) => {
                let target_set: HashSet<&str> = targets.iter().map(String::as_str).collect();
                Some(
                    all_ids
                        .iter()
                        .filter(|id| !target_set.contains(id.as_str()))
                        .cloned()
                        .collect(),
                )
            }
            None => Some(Vec::new()),
        },
        Some(existing) => {
            let target_set: HashSet<&str> = match target_ids {
                Some(targets) => targets.iter().map(String::as_str).collect(),
                None => existing.iter().map(String::as_str).collect(),
            };
            Some(
                existing
                    .iter()
                    .filter(|id| !target_set.contains(id.as_str()))
                    .cloned()
                    .collect(),
            )
        }
    }
}

/// Moves `id` up (`delta = -1`) or down (`delta = 1`) in an explicit enabled list.
#[must_use]
pub fn move_enabled(enabled_ids: &EnabledIds, id: &str, delta: isize) -> EnabledIds {
    let Some(existing) = enabled_ids else {
        return None;
    };
    let mut list = existing.clone();
    let Some(index) = list.iter().position(|candidate| candidate == id) else {
        return Some(list);
    };
    let Ok(new_index) = usize::try_from(index as isize + delta) else {
        return Some(list);
    };
    if new_index >= list.len() {
        return Some(list);
    }
    list.swap(index, new_index);
    Some(list)
}

fn get_sorted_ids(enabled_ids: &EnabledIds, all_ids: &[String]) -> Vec<String> {
    match enabled_ids {
        None => all_ids.to_vec(),
        Some(ids) => {
            let enabled_set: HashSet<&str> = ids.iter().map(String::as_str).collect();
            let mut result = ids.clone();
            for id in all_ids {
                if !enabled_set.contains(id.as_str()) {
                    result.push(id.clone());
                }
            }
            result
        }
    }
}

#[derive(Clone)]
struct ScopedModelItem {
    full_id: String,
    model: Option<Model>,
    enabled: bool,
}

/// Initial state passed to [`ScopedModelsSelectorComponent`].
#[derive(Clone, Debug)]
pub struct ScopedModelsConfig {
    /// All available models.
    pub all_models: Vec<Model>,
    /// Explicitly enabled model ids (`provider/id`), or `None` when all are enabled.
    pub enabled_model_ids: EnabledIds,
    /// Optional status banner text (e.g. "Refreshing model catalogs…").
    pub refresh_status: Option<String>,
}

/// Status severity for [`ScopedModelsSelectorComponent::set_refresh_status`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshStatusKind {
    Muted,
    Success,
    Warning,
}

impl RefreshStatusKind {
    fn theme_token(self) -> &'static str {
        match self {
            Self::Muted => "muted",
            Self::Success => "success",
            Self::Warning => "warning",
        }
    }
}

/// Callbacks triggered by [`ScopedModelsSelectorComponent`].
pub struct ScopedModelsCallbacks {
    /// Called whenever the enabled model set or order changes in memory.
    pub on_change: Box<dyn FnMut(EnabledIds)>,
    /// Called when the user presses `app.models.save` to persist to settings.
    pub on_persist: Box<dyn FnMut(EnabledIds)>,
    /// Called when the user closes the selector.
    pub on_cancel: Box<dyn FnMut()>,
}

/// Component for enabling/disabling and reordering models for Ctrl+P cycling.
pub struct ScopedModelsSelectorComponent {
    container: Container,
    models_by_id: HashMap<String, Model>,
    all_ids: Vec<String>,
    enabled_ids: EnabledIds,
    filtered_items: Vec<ScopedModelItem>,
    selected_index: usize,
    search_input: Rc<RefCell<Input>>,
    focused: bool,
    list_container: Rc<RefCell<Container>>,
    footer_text: Rc<RefCell<Text>>,
    callbacks: ScopedModelsCallbacks,
    max_visible: usize,
    is_dirty: bool,
    refresh_status_text: Option<Rc<RefCell<Text>>>,
}

impl ScopedModelsSelectorComponent {
    /// Creates a new scoped-models configuration selector.
    #[must_use]
    pub fn new(config: ScopedModelsConfig, callbacks: ScopedModelsCallbacks) -> Self {
        let theme = current_theme();
        let mut models_by_id = HashMap::new();
        let mut all_ids = Vec::with_capacity(config.all_models.len());
        for model in config.all_models {
            let full_id = format!("{}/{}", model.provider.as_str(), model.id);
            models_by_id.insert(full_id.clone(), model);
            all_ids.push(full_id);
        }

        let enabled_ids = config.enabled_model_ids;
        let filtered_items = build_items(&enabled_ids, &all_ids, &models_by_id);

        let mut container = Container::new();
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("accent", &theme.bold("Model Configuration")),
            0,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg(
                "muted",
                &format!(
                    "Session-only. {} to save to settings.",
                    key_display_text("app.models.save")
                ),
            ),
            0,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let search_input = Rc::new(RefCell::new(Input::new(InputOptions::default())));
        container.add_child(Rc::clone(&search_input) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let list_container = Rc::new(RefCell::new(Container::new()));
        container.add_child(Rc::clone(&list_container) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let refresh_status_text = config.refresh_status.map(|status| {
            let text = Rc::new(RefCell::new(Text::new(
                theme.fg("muted", &format!("  {status}")),
                0,
                0,
                None,
            )));
            container.add_child(Rc::clone(&text) as SharedComponent);
            text
        });

        let footer_str = format_footer_text(&enabled_ids, &all_ids, &models_by_id, false);
        let footer_text = Rc::new(RefCell::new(Text::new(footer_str, 0, 0, None)));
        container.add_child(Rc::clone(&footer_text) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        let mut selector = Self {
            container,
            models_by_id,
            all_ids,
            enabled_ids,
            filtered_items,
            selected_index: 0,
            search_input,
            focused: false,
            list_container,
            footer_text,
            callbacks,
            max_visible: 8,
            is_dirty: false,
            refresh_status_text,
        };
        selector.update_list();
        selector
    }

    /// Replaces the model catalog after a background refresh while keeping selection if present.
    pub fn update_models(&mut self, models: &[Model], enabled_model_ids: Option<EnabledIds>) {
        let selected_id = self
            .filtered_items
            .get(self.selected_index)
            .map(|item| item.full_id.clone());
        if let Some(enabled) = enabled_model_ids {
            self.enabled_ids = enabled;
        }
        self.models_by_id.clear();
        self.all_ids.clear();
        for model in models {
            let full_id = format!("{}/{}", model.provider.as_str(), model.id);
            self.models_by_id.insert(full_id.clone(), model.clone());
            self.all_ids.push(full_id);
        }
        self.refresh();
        if let Some(id) = selected_id
            && let Some(idx) = self
                .filtered_items
                .iter()
                .position(|item| item.full_id == id)
        {
            self.selected_index = idx;
            self.update_list();
        }
    }

    /// Updates the refresh status banner text when present.
    pub fn set_refresh_status(&mut self, message: &str, kind: RefreshStatusKind) {
        if let Some(text) = &self.refresh_status_text {
            let theme = current_theme();
            text.borrow_mut()
                .set_text(theme.fg(kind.theme_token(), &format!("  {message}")));
        }
    }

    /// Returns a handle to the search input.
    #[must_use]
    pub fn search_input(&self) -> &Rc<RefCell<Input>> {
        &self.search_input
    }

    /// Returns the current enabled model id list (`None` means all enabled).
    #[must_use]
    pub fn enabled_ids(&self) -> Option<&[String]> {
        self.enabled_ids.as_deref()
    }

    fn refresh(&mut self) {
        let query = self.search_input.borrow().value().to_owned();
        let items = build_items(&self.enabled_ids, &self.all_ids, &self.models_by_id);
        self.filtered_items = if query.is_empty() {
            items
        } else {
            fuzzy_filter(items, &query, |item| match &item.model {
                Some(model) => get_model_search_text(&ModelSearchItem {
                    id: model.id.clone(),
                    provider: model.provider.as_str().to_owned(),
                    name: Some(model.name.clone()),
                }),
                None => item.full_id.clone(),
            })
        };
        self.selected_index = if self.filtered_items.is_empty() {
            0
        } else {
            self.selected_index.min(self.filtered_items.len() - 1)
        };
        self.update_list();
        self.footer_text.borrow_mut().set_text(format_footer_text(
            &self.enabled_ids,
            &self.all_ids,
            &self.models_by_id,
            self.is_dirty,
        ));
    }

    fn notify_change(&mut self) {
        (self.callbacks.on_change)(self.enabled_ids.clone());
    }

    fn update_list(&mut self) {
        let theme = current_theme();
        let mut list = self.list_container.borrow_mut();
        list.clear();

        if self.filtered_items.is_empty() {
            list.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg("muted", "  No matching models"),
                0,
                0,
                None,
            ))) as SharedComponent);
            return;
        }

        let len = self.filtered_items.len();
        let start_index = len
            .saturating_sub(self.max_visible)
            .min(self.selected_index.saturating_sub(self.max_visible / 2));
        let end_index = (start_index + self.max_visible).min(len);

        for (i, item) in self
            .filtered_items
            .iter()
            .enumerate()
            .take(end_index)
            .skip(start_index)
        {
            let is_selected = i == self.selected_index;
            let prefix = if is_selected {
                theme.fg("accent", "→ ")
            } else {
                "  ".to_owned()
            };
            let id = item
                .model
                .as_ref()
                .map(|m| m.id.as_str())
                .unwrap_or(&item.full_id);
            let styled_id = if item.model.is_some() {
                id.to_owned()
            } else {
                theme.strikethrough(id)
            };
            let model_text = if is_selected {
                theme.fg("accent", &styled_id)
            } else {
                styled_id
            };
            let name_text = item
                .model
                .as_ref()
                .and_then(|m| get_distinct_model_name(&m.id, Some(&m.name)))
                .map(|name| theme.fg("muted", &format!(" ({name})")))
                .unwrap_or_default();
            let provider_badge = theme.fg(
                "muted",
                &match &item.model {
                    Some(m) => format!(" [{}]", m.provider.as_str()),
                    None => " [unavailable]".to_owned(),
                },
            );
            let status = if item.model.is_some() && item.enabled {
                theme.fg("accent", "✓ ")
            } else {
                "  ".to_owned()
            };
            list.add_child(Rc::new(RefCell::new(Text::new(
                format!("{prefix}{status}{model_text}{name_text}{provider_badge}"),
                0,
                0,
                None,
            ))) as SharedComponent);
        }

        if start_index > 0 || end_index < len {
            list.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg("muted", &format!("  ({}/{len})", self.selected_index + 1)),
                0,
                0,
                None,
            ))) as SharedComponent);
        }

        if let Some(selected) = self.filtered_items.get(self.selected_index) {
            list.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            let label = match &selected.model {
                Some(m) => format!("  Model Name: {}", m.name),
                None => "  Model unavailable".to_owned(),
            };
            list.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg("muted", &label),
                0,
                0,
                None,
            ))) as SharedComponent);
        }
    }
}

fn build_items(
    enabled_ids: &EnabledIds,
    all_ids: &[String],
    models_by_id: &HashMap<String, Model>,
) -> Vec<ScopedModelItem> {
    get_sorted_ids(enabled_ids, all_ids)
        .into_iter()
        .map(|id| ScopedModelItem {
            model: models_by_id.get(&id).cloned(),
            enabled: is_enabled(enabled_ids, &id),
            full_id: id,
        })
        .collect()
}

fn format_footer_text(
    enabled_ids: &EnabledIds,
    all_ids: &[String],
    models_by_id: &HashMap<String, Model>,
    is_dirty: bool,
) -> String {
    let theme = current_theme();
    let count_text = match enabled_ids {
        None => "all enabled".to_owned(),
        Some(ids) => {
            let enabled_count = ids
                .iter()
                .filter(|id| models_by_id.contains_key(*id))
                .count();
            let unavailable_count = ids
                .iter()
                .filter(|id| !models_by_id.contains_key(*id))
                .count();
            if unavailable_count > 0 {
                format!(
                    "{enabled_count}/{} enabled · {unavailable_count} unavailable",
                    all_ids.len()
                )
            } else {
                format!("{enabled_count}/{} enabled", all_ids.len())
            }
        }
    };
    let parts = [
        format!("{} toggle", key_display_text("tui.select.confirm")),
        format!("{} all", key_display_text("app.models.enableAll")),
        format!("{} clear", key_display_text("app.models.clearAll")),
        format!("{} provider", key_display_text("app.models.toggleProvider")),
        format!(
            "{}/{} reorder",
            key_display_text("app.models.reorderUp"),
            key_display_text("app.models.reorderDown")
        ),
        format!("{} save", key_display_text("app.models.save")),
        count_text,
    ];
    let joined = parts.join(" · ");
    if is_dirty {
        format!(
            "{}{}",
            theme.fg("dim", &format!("  {joined} ")),
            theme.fg("warning", "(unsaved)")
        )
    } else {
        theme.fg("dim", &format!("  {joined}"))
    }
}

impl Component for ScopedModelsSelectorComponent {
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

    fn captures_viewport_input(&self) -> bool {
        true
    }

    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();

        if kb.matches(data, "tui.select.up") {
            if self.filtered_items.is_empty() {
                return;
            }
            self.selected_index = if self.selected_index == 0 {
                self.filtered_items.len() - 1
            } else {
                self.selected_index - 1
            };
            self.update_list();
            return;
        }
        if kb.matches(data, "tui.select.down") {
            if self.filtered_items.is_empty() {
                return;
            }
            self.selected_index = if self.selected_index == self.filtered_items.len() - 1 {
                0
            } else {
                self.selected_index + 1
            };
            self.update_list();
            return;
        }
        if let Some(page_index) = get_select_page_index(
            &kb,
            data,
            self.selected_index,
            self.filtered_items.len(),
            self.max_visible,
        ) {
            if self.filtered_items.is_empty() {
                return;
            }
            self.selected_index = page_index;
            self.update_list();
            return;
        }

        let reorder_up = kb.matches(data, "app.models.reorderUp");
        let reorder_down = kb.matches(data, "app.models.reorderDown");
        if reorder_up || reorder_down {
            let Some(enabled_ids) = self.enabled_ids.as_ref() else {
                return;
            };
            let Some(item) = self.filtered_items.get(self.selected_index).cloned() else {
                return;
            };
            if is_enabled(&self.enabled_ids, &item.full_id)
                && let Some(current_index) = enabled_ids
                    .iter()
                    .position(|candidate| candidate == &item.full_id)
            {
                let delta: isize = if reorder_up { -1 } else { 1 };
                if let Ok(new_index) = usize::try_from(current_index as isize + delta)
                    && new_index < enabled_ids.len()
                {
                    self.enabled_ids = move_enabled(&self.enabled_ids, &item.full_id, delta);
                    self.is_dirty = true;
                    self.selected_index =
                        usize::try_from(self.selected_index as isize + delta).unwrap_or(0);
                    self.refresh();
                    self.notify_change();
                }
            }
            return;
        }

        if kb.matches(data, "tui.select.confirm") {
            if let Some(item) = self.filtered_items.get(self.selected_index).cloned() {
                self.enabled_ids = toggle_enabled(&self.enabled_ids, &self.all_ids, &item.full_id);
                self.is_dirty = true;
                self.refresh();
                self.notify_change();
            }
            return;
        }

        if kb.matches(data, "app.models.enableAll") {
            let has_query = !self.search_input.borrow().value().is_empty();
            let filtered_ids: Option<Vec<String>> = has_query.then(|| {
                self.filtered_items
                    .iter()
                    .map(|item| item.full_id.clone())
                    .collect()
            });
            self.enabled_ids =
                enable_all(&self.enabled_ids, &self.all_ids, filtered_ids.as_deref());
            self.is_dirty = true;
            self.refresh();
            self.notify_change();
            return;
        }

        if kb.matches(data, "app.models.clearAll") {
            let has_query = !self.search_input.borrow().value().is_empty();
            let filtered_ids: Option<Vec<String>> = has_query.then(|| {
                self.filtered_items
                    .iter()
                    .map(|item| item.full_id.clone())
                    .collect()
            });
            self.enabled_ids = clear_all(&self.enabled_ids, &self.all_ids, filtered_ids.as_deref());
            self.is_dirty = true;
            self.refresh();
            self.notify_change();
            return;
        }

        if kb.matches(data, "app.models.toggleProvider") {
            if let Some(item) = self.filtered_items.get(self.selected_index).cloned()
                && let Some(model) = item.model
            {
                let provider = model.provider;
                let provider_ids: Vec<String> = self
                    .all_ids
                    .iter()
                    .filter(|id| {
                        self.models_by_id
                            .get(*id)
                            .is_some_and(|candidate| candidate.provider == provider)
                    })
                    .cloned()
                    .collect();
                let all_provider_enabled = provider_ids
                    .iter()
                    .all(|id| is_enabled(&self.enabled_ids, id));
                self.enabled_ids = if all_provider_enabled {
                    clear_all(&self.enabled_ids, &self.all_ids, Some(&provider_ids))
                } else {
                    enable_all(&self.enabled_ids, &self.all_ids, Some(&provider_ids))
                };
                self.is_dirty = true;
                self.refresh();
                self.notify_change();
            }
            return;
        }

        if kb.matches(data, "app.models.save") {
            (self.callbacks.on_persist)(self.enabled_ids.clone());
            self.is_dirty = false;
            self.footer_text.borrow_mut().set_text(format_footer_text(
                &self.enabled_ids,
                &self.all_ids,
                &self.models_by_id,
                false,
            ));
            return;
        }

        if matches_key(data, &Key::ctrl("c")) {
            let has_query = !self.search_input.borrow().value().is_empty();
            if has_query {
                self.search_input.borrow_mut().set_value("");
                self.refresh();
            } else {
                (self.callbacks.on_cancel)();
            }
            return;
        }

        if matches_key(data, &Key::escape()) {
            (self.callbacks.on_cancel)();
            return;
        }

        let prev = self.search_input.borrow().value().to_owned();
        self.search_input.borrow_mut().handle_input(data);
        let next = self.search_input.borrow().value().to_owned();
        if next == prev {
            return;
        }
        if !next.is_empty() {
            self.selected_index = 0;
        }
        self.refresh();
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
    use super::*;

    #[test]
    fn scope_state_helpers_normalize_toggle_enable_clear_and_move() {
        let all = vec!["a/1".to_owned(), "a/2".to_owned(), "b/1".to_owned()];
        let after_toggle = toggle_enabled(&None, &all, "a/2");
        assert_eq!(after_toggle, Some(vec!["a/1".to_owned(), "b/1".to_owned()]));

        // Re-enabling the final model collapses back to None
        let back_to_all = toggle_enabled(&after_toggle, &all, "a/2");
        assert_eq!(back_to_all, None);

        let moved = move_enabled(&after_toggle, "b/1", -1);
        assert_eq!(moved, Some(vec!["b/1".to_owned(), "a/1".to_owned()]));

        let cleared = clear_all(&None, &all, Some(&["a/1".to_owned()]));
        assert_eq!(cleared, Some(vec!["a/2".to_owned(), "b/1".to_owned()]));

        let enabled = enable_all(&cleared, &all, Some(&["a/1".to_owned()]));
        assert_eq!(enabled, None);
    }

    #[test]
    fn ctrl_c_clears_query_before_cancelling() {
        let cancelled = Rc::new(std::cell::Cell::new(false));
        let cancelled_flag = Rc::clone(&cancelled);
        let mut selector = ScopedModelsSelectorComponent::new(
            ScopedModelsConfig {
                all_models: Vec::new(),
                enabled_model_ids: None,
                refresh_status: None,
            },
            ScopedModelsCallbacks {
                on_change: Box::new(|_| {}),
                on_persist: Box::new(|_| {}),
                on_cancel: Box::new(move || cancelled_flag.set(true)),
            },
        );
        selector.search_input().borrow_mut().set_value("sonnet");
        selector.handle_input("\x03");
        assert!(!cancelled.get());
        assert_eq!(selector.search_input().borrow().value(), "");

        selector.handle_input("\x03");
        assert!(cancelled.get());
    }
}
