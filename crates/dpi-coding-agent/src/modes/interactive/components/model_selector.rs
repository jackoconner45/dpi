// Searchable model selector component, ported from
// `modes/interactive/components/model-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use dpi_ai::models_registry::models_are_equal;
use dpi_ai_core::model::{AnyModel, Model};
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::components::input::{Input, InputOptions};
use dpi_tui::fuzzy::fuzzy_filter;
use dpi_tui::keybindings::{get_keybindings, get_select_page_index};
use dpi_tui::render_handle::RenderHandle;

use crate::core::agent_session::seams::ScopedModel;
use crate::core::model_runtime::{ModelRuntime, RefreshResult};
use crate::modes::interactive::components::keybinding_hints::{key_display_text, key_hint_active};
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::model_search::{
    ModelSearchItem, get_distinct_model_name, get_model_selector_search_text,
};
use crate::modes::interactive::theme::theme::current_theme;

const MAX_VISIBLE: usize = 10;

/// Switching scope between all configured models and `--models`/scoped models.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelScope {
    /// Every available model from configured providers.
    All,
    /// Only the models in the configured scope.
    Scoped,
}

/// Reference to the saved default provider/model pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultModelReference {
    /// Provider identifier.
    pub provider: String,
    /// Model identifier within the provider.
    pub id: String,
}

#[derive(Clone)]
struct ModelItem {
    provider: String,
    id: String,
    model: Model,
}

/// Callback invoked when choosing a model in the selector.
pub type ModelSelectCallback = Box<dyn FnMut(&Model)>;

/// Callbacks invoked by [`ModelSelectorComponent`].
pub struct ModelSelectorCallbacks {
    /// Selected a model for the active session.
    pub on_select: ModelSelectCallback,
    /// Optional callback to select and save the model as default (`app.models.save`).
    pub on_select_as_default: Option<ModelSelectCallback>,
    /// Cancelled selection.
    pub on_cancel: Box<dyn FnMut()>,
}

/// Bordered searchable model selector supporting scoped filtering and catalog refresh updates.
pub struct ModelSelectorComponent {
    container: Container,
    search_input: Rc<RefCell<Input>>,
    focused: bool,
    list_container: Rc<RefCell<Container>>,
    all_models: Vec<ModelItem>,
    scoped_model_items: Vec<ModelItem>,
    active_models: Vec<ModelItem>,
    filtered_models: Vec<ModelItem>,
    selected_index: usize,
    current_model: Option<Model>,
    model_runtime: Arc<ModelRuntime>,
    callbacks: ModelSelectorCallbacks,
    error_message: Option<String>,
    refresh_status_message: String,
    refresh_status_success: bool,
    render_handle: Option<RenderHandle>,
    scoped_models: Vec<ScopedModel>,
    default_model: Option<DefaultModelReference>,
    scope: ModelScope,
    scope_text: Option<Rc<RefCell<Text>>>,
    scope_hint_text: Option<Rc<RefCell<Text>>>,
    closed: bool,
}

impl ModelSelectorComponent {
    /// Creates a new model selector from a snapshot of `model_runtime`.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        render_handle: Option<RenderHandle>,
        current_model: Option<Model>,
        model_runtime: Arc<ModelRuntime>,
        scoped_models: Vec<ScopedModel>,
        callbacks: ModelSelectorCallbacks,
        initial_search_input: Option<&str>,
        default_model: Option<DefaultModelReference>,
    ) -> Self {
        let theme = current_theme();
        let scope = if scoped_models.is_empty() {
            ModelScope::All
        } else {
            ModelScope::Scoped
        };

        let mut container = Container::new();
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let (scope_text, scope_hint_text) = if !scoped_models.is_empty() {
            let scope_text = Rc::new(RefCell::new(Text::new(
                format_scope_text(scope),
                0,
                0,
                None,
            )));
            container.add_child(Rc::clone(&scope_text) as SharedComponent);
            let scope_hint = Rc::new(RefCell::new(Text::new(
                format!(
                    "{}{}",
                    key_hint_active("tui.input.tab", "scope"),
                    theme.fg("muted", " (all/scoped)")
                ),
                0,
                0,
                None,
            )));
            container.add_child(Rc::clone(&scope_hint) as SharedComponent);
            (Some(scope_text), Some(scope_hint))
        } else {
            container.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg(
                    "warning",
                    "Only showing models from configured providers. Use /login to add providers.",
                ),
                0,
                0,
                None,
            ))) as SharedComponent);
            (None, None)
        };

        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let mut input = Input::new(InputOptions::default());
        if let Some(initial) = initial_search_input {
            input.set_value(initial);
        }
        let search_input = Rc::new(RefCell::new(input));
        container.add_child(Rc::clone(&search_input) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let list_container = Rc::new(RefCell::new(Container::new()));
        container.add_child(Rc::clone(&list_container) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        if callbacks.on_select_as_default.is_some() {
            let hint = format!(
                "  {} to select · {} to set as default · {} to cancel",
                key_display_text("tui.select.confirm"),
                key_display_text("app.models.save"),
                key_display_text("tui.select.cancel"),
            );
            container.add_child(
                Rc::new(RefCell::new(Text::new(theme.fg("dim", &hint), 0, 0, None)))
                    as SharedComponent,
            );
        }

        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        let mut selector = Self {
            container,
            search_input,
            focused: false,
            list_container,
            all_models: Vec::new(),
            scoped_model_items: Vec::new(),
            active_models: Vec::new(),
            filtered_models: Vec::new(),
            selected_index: 0,
            current_model,
            model_runtime,
            callbacks,
            error_message: None,
            refresh_status_message: "Refreshing model catalogs…".to_owned(),
            refresh_status_success: false,
            render_handle,
            scoped_models,
            default_model,
            scope,
            scope_text,
            scope_hint_text,
            closed: false,
        };

        selector.load_models_from_snapshot();
        if let Some(initial) = initial_search_input.filter(|s| !s.is_empty()) {
            selector.filter_models(initial, None);
        } else {
            selector.update_list();
        }
        if let Some(handle) = &selector.render_handle {
            handle.request_render();
        }
        selector
    }

    /// Marks the selector closed so late refresh completions become no-ops.
    pub fn dispose(&mut self) {
        self.closed = true;
    }

    /// Applies the outcome of an async `ModelRuntime::refresh()` call, reloading the snapshot.
    pub fn apply_refresh_result(&mut self, result: RefreshResult, timed_out: bool) {
        if self.closed {
            return;
        }
        self.refresh_status_message.clear();
        if result.aborted && timed_out {
            self.error_message = Some("Model refresh timed out; showing cached models.".to_owned());
        } else if result.errors.len() == 1 {
            let first = result
                .errors
                .keys()
                .next()
                .map(String::as_str)
                .unwrap_or("");
            self.error_message = Some(format!("Could not refresh {first}; showing cached models."));
        } else if result.errors.len() > 1 {
            let names = result.errors.keys().cloned().collect::<Vec<_>>().join(", ");
            self.error_message = Some(format!(
                "Could not refresh {} model catalogs ({names}); showing cached models.",
                result.errors.len()
            ));
        } else {
            self.error_message = self.model_runtime.get_error();
            if self.error_message.is_none() {
                self.refresh_status_message = "Model catalogs refreshed.".to_owned();
                self.refresh_status_success = true;
            }
        }
        let selected_model = self
            .filtered_models
            .get(self.selected_index)
            .map(|item| item.model.clone());
        self.load_models_from_snapshot();
        let query = self.search_input.borrow().value().to_owned();
        self.filter_models(&query, selected_model.as_ref());
        if let Some(handle) = &self.render_handle {
            handle.request_render();
        }
    }

    /// Applies a refresh failure message when an outer async refresh task errors or times out.
    pub fn apply_refresh_error(&mut self, error: &str, timed_out: bool) {
        if self.closed {
            return;
        }
        self.refresh_status_message.clear();
        self.error_message = Some(if timed_out {
            "Model refresh timed out; showing cached models.".to_owned()
        } else {
            format!("Could not refresh model catalogs: {error}")
        });
        self.update_list();
        if let Some(handle) = &self.render_handle {
            handle.request_render();
        }
    }

    /// Returns a handle to the search input.
    #[must_use]
    pub fn search_input(&self) -> &Rc<RefCell<Input>> {
        &self.search_input
    }

    /// Returns the currently highlighted model, if any.
    #[must_use]
    pub fn selected_model(&self) -> Option<&Model> {
        self.filtered_models
            .get(self.selected_index)
            .map(|item| &item.model)
    }

    /// Returns the active scope (`All` or `Scoped`).
    #[must_use]
    pub fn scope(&self) -> ModelScope {
        self.scope
    }

    fn load_models_from_snapshot(&mut self) {
        let models = self
            .model_runtime
            .get_available_snapshot()
            .into_iter()
            .map(|model| ModelItem {
                provider: model.provider.as_str().to_owned(),
                id: model.id.clone(),
                model,
            })
            .collect();
        self.all_models = self.sort_models(models);

        for scoped in &mut self.scoped_models {
            if let Some(refreshed) = self
                .model_runtime
                .get_model(scoped.model.provider.as_str(), &scoped.model.id)
            {
                scoped.model = refreshed;
            }
        }
        self.scoped_model_items = self
            .scoped_models
            .iter()
            .map(|scoped| ModelItem {
                provider: scoped.model.provider.as_str().to_owned(),
                id: scoped.model.id.clone(),
                model: scoped.model.clone(),
            })
            .collect();

        self.active_models = match self.scope {
            ModelScope::Scoped => self.scoped_model_items.clone(),
            ModelScope::All => self.all_models.clone(),
        };
        self.filtered_models = self.active_models.clone();

        let current_index = self.filtered_models.iter().position(|item| {
            self.current_model
                .as_ref()
                .is_some_and(|cur| models_equal(cur, &item.model))
        });
        self.selected_index = current_index.unwrap_or_else(|| {
            if self.filtered_models.is_empty() {
                0
            } else {
                self.selected_index.min(self.filtered_models.len() - 1)
            }
        });
    }

    fn sort_models(&self, mut models: Vec<ModelItem>) -> Vec<ModelItem> {
        models.sort_by(|a, b| {
            let a_cur = self
                .current_model
                .as_ref()
                .is_some_and(|cur| models_equal(cur, &a.model));
            let b_cur = self
                .current_model
                .as_ref()
                .is_some_and(|cur| models_equal(cur, &b.model));
            match (a_cur, b_cur) {
                (true, false) => return std::cmp::Ordering::Less,
                (false, true) => return std::cmp::Ordering::Greater,
                _ => {}
            }
            let a_def = self.is_default_model(&a.model);
            let b_def = self.is_default_model(&b.model);
            match (a_def, b_def) {
                (true, false) => return std::cmp::Ordering::Less,
                (false, true) => return std::cmp::Ordering::Greater,
                _ => {}
            }
            a.provider.cmp(&b.provider)
        });
        models
    }

    fn is_default_model(&self, model: &Model) -> bool {
        self.default_model
            .as_ref()
            .is_some_and(|d| d.provider == model.provider.as_str() && d.id == model.id)
    }

    fn set_scope(&mut self, scope: ModelScope) {
        if self.scope == scope {
            return;
        }
        self.scope = scope;
        self.active_models = match scope {
            ModelScope::Scoped => self.scoped_model_items.clone(),
            ModelScope::All => self.all_models.clone(),
        };
        let current_index = self.active_models.iter().position(|item| {
            self.current_model
                .as_ref()
                .is_some_and(|cur| models_equal(cur, &item.model))
        });
        self.selected_index = current_index.unwrap_or(0);
        let query = self.search_input.borrow().value().to_owned();
        self.filter_models(&query, None);
        if let Some(text) = &self.scope_text {
            text.borrow_mut().set_text(format_scope_text(self.scope));
        }
    }

    fn filter_models(&mut self, query: &str, preferred_model: Option<&Model>) {
        if !query.is_empty() {
            let default_ref = self.default_model.clone();
            let filtered = fuzzy_filter(self.active_models.clone(), query, |item| {
                let is_def = default_ref
                    .as_ref()
                    .is_some_and(|d| d.provider == item.provider && d.id == item.id);
                let base = get_model_selector_search_text(&ModelSearchItem {
                    id: item.id.clone(),
                    provider: item.provider.clone(),
                    name: Some(item.model.name.clone()),
                });
                if is_def {
                    format!("{base} default")
                } else {
                    base
                }
            });

            if is_default_search(query) {
                let default_items: Vec<ModelItem> = self
                    .active_models
                    .iter()
                    .filter(|item| self.is_default_model(&item.model))
                    .cloned()
                    .collect();
                let default_keys: HashSet<(&str, &str)> = default_items
                    .iter()
                    .map(|item| (item.provider.as_str(), item.id.as_str()))
                    .collect();
                let mut merged = default_items.clone();
                for item in filtered {
                    if !default_keys.contains(&(item.provider.as_str(), item.id.as_str())) {
                        merged.push(item);
                    }
                }
                self.filtered_models = merged;
            } else {
                self.filtered_models = filtered;
            }
        } else {
            self.filtered_models = self.active_models.clone();
        }

        let preferred_index = preferred_model.and_then(|pref| {
            self.filtered_models
                .iter()
                .position(|item| models_equal(pref, &item.model))
        });
        self.selected_index = if let Some(idx) = preferred_index {
            idx
        } else if !query.is_empty() || self.filtered_models.is_empty() {
            0
        } else {
            self.selected_index.min(self.filtered_models.len() - 1)
        };
        self.update_list();
    }

    fn update_list(&mut self) {
        let theme = current_theme();
        let mut list = self.list_container.borrow_mut();
        list.clear();

        let len = self.filtered_models.len();
        let start_index = len
            .saturating_sub(MAX_VISIBLE)
            .min(self.selected_index.saturating_sub(MAX_VISIBLE / 2));
        let end_index = (start_index + MAX_VISIBLE).min(len);

        for (i, item) in self
            .filtered_models
            .iter()
            .enumerate()
            .take(end_index)
            .skip(start_index)
        {
            let is_selected = i == self.selected_index;
            let is_current = self
                .current_model
                .as_ref()
                .is_some_and(|cur| models_equal(cur, &item.model));
            let is_default = self.is_default_model(&item.model);
            let default_badge = if is_default {
                theme.fg("muted", " · default")
            } else {
                String::new()
            };
            let cursor = if is_selected {
                theme.fg("accent", "→ ")
            } else {
                "  ".to_owned()
            };
            let current_marker = if is_current {
                theme.fg("accent", "✓ ")
            } else {
                "  ".to_owned()
            };
            let model_text = if is_selected {
                theme.fg("accent", &item.id)
            } else {
                item.id.clone()
            };
            let name_text = get_distinct_model_name(&item.id, Some(&item.model.name))
                .map(|name| theme.fg("muted", &format!(" ({name})")))
                .unwrap_or_default();
            let provider_badge = theme.fg("muted", &format!("[{}]", item.provider));
            let line = format!(
                "{cursor}{current_marker}{model_text}{name_text} {provider_badge}{default_badge}"
            );
            list.add_child(Rc::new(RefCell::new(Text::new(line, 0, 0, None))) as SharedComponent);
        }

        if start_index > 0 || end_index < len {
            let scroll_info = theme.fg("muted", &format!("  ({}/{len})", self.selected_index + 1));
            list.add_child(
                Rc::new(RefCell::new(Text::new(scroll_info, 0, 0, None))) as SharedComponent
            );
        }

        if let Some(error) = &self.error_message {
            for line in error.split('\n') {
                list.add_child(
                    Rc::new(RefCell::new(Text::new(theme.fg("error", line), 0, 0, None)))
                        as SharedComponent,
                );
            }
        } else if self.filtered_models.is_empty() {
            list.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg("muted", "  No matching models"),
                0,
                0,
                None,
            ))) as SharedComponent);
        } else if let Some(selected) = self.filtered_models.get(self.selected_index) {
            list.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            list.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg("muted", &format!("  Model Name: {}", selected.model.name)),
                0,
                0,
                None,
            ))) as SharedComponent);
        }

        if !self.refresh_status_message.is_empty() {
            let color = if self.refresh_status_success {
                "success"
            } else {
                "muted"
            };
            list.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            list.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg(color, &format!("  {}", self.refresh_status_message)),
                0,
                0,
                None,
            ))) as SharedComponent);
        }
    }

    fn handle_select(&mut self, model: &Model) {
        self.dispose();
        (self.callbacks.on_select)(model);
    }
}

fn models_equal(a: &Model, b: &Model) -> bool {
    models_are_equal(
        Some(&AnyModel::from(a.clone())),
        Some(&AnyModel::from(b.clone())),
    )
}

fn format_scope_text(scope: ModelScope) -> String {
    let theme = current_theme();
    let all_text = if scope == ModelScope::All {
        theme.fg("accent", "all")
    } else {
        theme.fg("muted", "all")
    };
    let scoped_text = if scope == ModelScope::Scoped {
        theme.fg("accent", "scoped")
    } else {
        theme.fg("muted", "scoped")
    };
    format!(
        "{}{}{}{}",
        theme.fg("muted", "Scope: "),
        all_text,
        theme.fg("muted", " | "),
        scoped_text
    )
}

fn is_default_search(query: &str) -> bool {
    let normalized = query.trim().to_ascii_lowercase();
    !normalized.is_empty() && "default".starts_with(&normalized)
}

impl Component for ModelSelectorComponent {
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

    fn handle_input(&mut self, key_data: &str) {
        let kb = get_keybindings();
        let page_index = get_select_page_index(
            &kb,
            key_data,
            self.selected_index,
            self.filtered_models.len(),
            MAX_VISIBLE,
        );

        if kb.matches(key_data, "tui.input.tab") {
            if !self.scoped_model_items.is_empty() {
                let next_scope = match self.scope {
                    ModelScope::All => ModelScope::Scoped,
                    ModelScope::Scoped => ModelScope::All,
                };
                self.set_scope(next_scope);
                if let Some(hint) = &self.scope_hint_text {
                    let theme = current_theme();
                    hint.borrow_mut().set_text(format!(
                        "{}{}",
                        key_hint_active("tui.input.tab", "scope"),
                        theme.fg("muted", " (all/scoped)")
                    ));
                }
            }
            return;
        }

        if kb.matches(key_data, "tui.select.up") {
            if self.filtered_models.is_empty() {
                return;
            }
            self.selected_index = if self.selected_index == 0 {
                self.filtered_models.len() - 1
            } else {
                self.selected_index - 1
            };
            self.update_list();
        } else if kb.matches(key_data, "tui.select.down") {
            if self.filtered_models.is_empty() {
                return;
            }
            self.selected_index = if self.selected_index == self.filtered_models.len() - 1 {
                0
            } else {
                self.selected_index + 1
            };
            self.update_list();
        } else if let Some(page_idx) = page_index {
            if self.filtered_models.is_empty() {
                return;
            }
            self.selected_index = page_idx;
            self.update_list();
        } else if kb.matches(key_data, "tui.select.confirm") {
            if let Some(selected) = self.filtered_models.get(self.selected_index).cloned() {
                self.handle_select(&selected.model);
            }
        } else if kb.matches(key_data, "tui.select.cancel") {
            self.dispose();
            (self.callbacks.on_cancel)();
        } else if kb.matches(key_data, "app.models.save")
            && self.callbacks.on_select_as_default.is_some()
        {
            if let Some(selected) = self.filtered_models.get(self.selected_index).cloned() {
                self.dispose();
                if let Some(cb) = self.callbacks.on_select_as_default.as_mut() {
                    cb(&selected.model);
                }
            }
        } else {
            let prev = self.search_input.borrow().value().to_owned();
            self.search_input.borrow_mut().handle_input(key_data);
            let next = self.search_input.borrow().value().to_owned();
            if next != prev {
                self.filter_models(&next, None);
            }
        }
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
    use crate::core::model_runtime::{ModelRuntimeOptions, PassthroughComposer};
    use std::cell::Cell;
    use std::collections::BTreeMap;

    fn test_runtime() -> Arc<ModelRuntime> {
        Arc::new(ModelRuntime::build(
            ModelRuntimeOptions {
                models_path: Some(None),
                allow_model_network: false,
                refresh_on_create: false,
                ..ModelRuntimeOptions::default()
            },
            "/nonexistent/agent",
            Vec::new(),
            Arc::new(PassthroughComposer),
        ))
    }

    #[test]
    fn scope_toggle_and_cancel_callbacks_work() {
        let runtime = test_runtime();
        let cancelled = Rc::new(Cell::new(false));
        let cancelled_flag = Rc::clone(&cancelled);
        let mut selector = ModelSelectorComponent::new(
            None,
            None,
            runtime,
            Vec::new(),
            ModelSelectorCallbacks {
                on_select: Box::new(|_| {}),
                on_select_as_default: None,
                on_cancel: Box::new(move || cancelled_flag.set(true)),
            },
            None,
            None,
        );
        selector.handle_input("\x1b");
        assert!(cancelled.get());
    }

    #[test]
    fn apply_refresh_result_surfaces_provider_errors() {
        let runtime = test_runtime();
        let mut selector = ModelSelectorComponent::new(
            None,
            None,
            runtime,
            Vec::new(),
            ModelSelectorCallbacks {
                on_select: Box::new(|_| {}),
                on_select_as_default: None,
                on_cancel: Box::new(|| {}),
            },
            None,
            None,
        );
        let mut errors = BTreeMap::new();
        errors.insert("anthropic".to_owned(), "network error".to_owned());
        selector.apply_refresh_result(
            RefreshResult {
                aborted: false,
                errors,
            },
            false,
        );
        let rendered = selector.render(100).join("\n");
        assert!(rendered.contains("Could not refresh anthropic"));
    }

    #[test]
    fn default_search_matches_prefix_of_default() {
        assert!(is_default_search("d"));
        assert!(is_default_search("DEF"));
        assert!(!is_default_search("xyz"));
    }
}
