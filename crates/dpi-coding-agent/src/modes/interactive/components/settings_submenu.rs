// Reusable single-step and multi-step settings submenus, ported from
// `modes/interactive/components/settings-submenu.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::components::input::{Input, InputOptions};
use dpi_tui::components::select_list::{
    ItemCallback, SelectItem, SelectList, SelectListLayoutOptions,
};
use dpi_tui::fuzzy::fuzzy_filter;
use dpi_tui::keybindings::get_keybindings;

use crate::modes::interactive::components::keybinding_hints::key_text;
use crate::modes::interactive::theme::theme::{current_theme, select_list_theme_arc};

const SUBMENU_SELECT_LIST_LAYOUT: SelectListLayoutOptions = SelectListLayoutOptions {
    min_primary_column_width: Some(12),
    max_primary_column_width: Some(32),
    truncate_primary: None,
};

/// Options configuring [`SelectSubmenu`].
#[derive(Clone, Default)]
pub struct SelectSubmenuOptions {
    /// Enable type-to-search fuzzy filtering.
    pub searchable: bool,
    /// Override select list column layout widths.
    pub layout: Option<SelectListLayoutOptions>,
}

/// Callback notified when submenu selection changes.
pub type SelectionChangeCallback = Box<dyn FnMut(&str)>;

/// Callbacks triggered by [`SelectSubmenu`].
pub struct SelectSubmenuCallbacks {
    pub on_select: Box<dyn FnMut(&str)>,
    pub on_cancel: Box<dyn FnMut()>,
    pub on_selection_change: Option<SelectionChangeCallback>,
}

/// Single-step titled select submenu with optional fuzzy search input.
pub struct SelectSubmenu {
    container: Container,
    select_list: Rc<RefCell<SelectList>>,
    list_child_index: usize,
    all_options: Vec<SelectItem>,
    list_layout: SelectListLayoutOptions,
    search_input: Option<Rc<RefCell<Input>>>,
    callbacks: Rc<RefCell<SelectSubmenuCallbacks>>,
}

impl SelectSubmenu {
    /// Builds a single-step submenu preselecting `current_value`.
    #[must_use]
    pub fn new(
        title: &str,
        description: &str,
        options: Vec<SelectItem>,
        current_value: &str,
        callbacks: SelectSubmenuCallbacks,
        submenu_options: SelectSubmenuOptions,
    ) -> Self {
        let theme = current_theme();
        let list_layout = submenu_options.layout.unwrap_or(SUBMENU_SELECT_LIST_LAYOUT);
        let callbacks = Rc::new(RefCell::new(callbacks));

        let mut container = Container::new();
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.bold(&theme.fg("accent", title)),
            0,
            0,
            None,
        ))) as SharedComponent);

        if !description.is_empty() {
            container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            container.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg("muted", description),
                0,
                0,
                None,
            ))) as SharedComponent);
        }

        let search_input = if submenu_options.searchable {
            container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            let input = Rc::new(RefCell::new(Input::new(InputOptions::default())));
            container.add_child(Rc::clone(&input) as SharedComponent);
            Some(input)
        } else {
            None
        };

        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let select_list = Rc::new(RefCell::new(build_select_list(
            &options,
            current_value,
            list_layout.clone(),
            &callbacks,
        )));
        let list_child_index = container.children().len();
        container.add_child(Rc::clone(&select_list) as SharedComponent);

        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        let keys_hint = format!(
            "{} to select · {} to go back",
            key_text("tui.select.confirm"),
            key_text("tui.select.cancel")
        );
        let hint = if submenu_options.searchable {
            format!("  Type to filter · {keys_hint}")
        } else {
            format!("  {keys_hint}")
        };
        container.add_child(
            Rc::new(RefCell::new(Text::new(theme.fg("dim", &hint), 0, 0, None))) as SharedComponent,
        );

        Self {
            container,
            select_list,
            list_child_index,
            all_options: options,
            list_layout,
            search_input,
            callbacks,
        }
    }

    fn apply_filter(&mut self, query: &str) {
        let filtered = if query.is_empty() {
            self.all_options.clone()
        } else {
            fuzzy_filter(self.all_options.clone(), query, |item| {
                format!(
                    "{} {}",
                    item.label,
                    item.description.as_deref().unwrap_or("")
                )
            })
        };
        let replacement =
            build_select_list(&filtered, "", self.list_layout.clone(), &self.callbacks);
        *self.select_list.borrow_mut() = replacement;
        let _ = self.list_child_index;
    }
}

fn build_select_list(
    options: &[SelectItem],
    preselect: &str,
    layout: SelectListLayoutOptions,
    callbacks: &Rc<RefCell<SelectSubmenuCallbacks>>,
) -> SelectList {
    let theme = current_theme();
    let mut list = SelectList::new(
        options.to_vec(),
        options.len().clamp(1, 10),
        select_list_theme_arc(theme),
        layout,
    );
    if let Some(idx) = options.iter().position(|o| o.value == preselect) {
        list.set_selected_index(idx);
    }

    let select_cb = Rc::clone(callbacks);
    list.on_select = Some(Box::new(move |item: &SelectItem| {
        (select_cb.borrow_mut().on_select)(&item.value);
    }) as ItemCallback);

    let cancel_cb = Rc::clone(callbacks);
    list.on_cancel = Some(Box::new(move || {
        (cancel_cb.borrow_mut().on_cancel)();
    }));

    if callbacks.borrow().on_selection_change.is_some() {
        let change_cb = Rc::clone(callbacks);
        list.on_selection_change = Some(Box::new(move |item: &SelectItem| {
            if let Some(cb) = change_cb.borrow_mut().on_selection_change.as_mut() {
                cb(&item.value);
            }
        }) as ItemCallback);
    }
    list
}

impl Component for SelectSubmenu {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        if let Some(search_input) = &self.search_input {
            let kb = get_keybindings();
            let is_nav = kb.matches(data, "tui.select.up")
                || kb.matches(data, "tui.select.down")
                || kb.matches(data, "tui.select.pageUp")
                || kb.matches(data, "tui.select.pageDown")
                || kb.matches(data, "tui.select.confirm")
                || kb.matches(data, "tui.select.cancel");
            if is_nav {
                self.select_list.borrow_mut().handle_input(data);
            } else {
                let prev = search_input.borrow().value().to_owned();
                search_input.borrow_mut().handle_input(data);
                let next = search_input.borrow().value().to_owned();
                if next != prev {
                    self.apply_filter(&next);
                }
            }
        } else {
            self.select_list.borrow_mut().handle_input(data);
        }
    }

    fn invalidate(&mut self) {
        self.container.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Shared selection map passed across steps in [`SteppedSubmenu`].
pub type StepContext = std::collections::BTreeMap<String, String>;

/// Text source for step title or description (static or context-dependent).
pub type StepTextFn = Rc<dyn Fn(&StepContext) -> String>;

/// Option builder callback for a single step in [`SteppedSubmenu`].
pub type StepOptionsFn = Rc<dyn Fn(&StepContext) -> Vec<SelectItem>>;

/// Optional preselection resolver for a single step in [`SteppedSubmenu`].
pub type StepPreselectFn = Rc<dyn Fn(&StepContext) -> Option<String>>;

/// One step definition inside a [`SteppedSubmenu`].
#[derive(Clone)]
pub struct SteppedSubmenuStep {
    /// Key under which the chosen value is stored in [`StepContext`].
    pub key: String,
    /// Title builder receiving prior selections.
    pub title: StepTextFn,
    /// Description builder receiving prior selections.
    pub description: StepTextFn,
    /// Options builder receiving prior selections.
    pub options: StepOptionsFn,
    /// Optional preselected value.
    pub preselect: Option<StepPreselectFn>,
    /// Enable fuzzy search for this step.
    pub searchable: bool,
    /// Optional custom column widths for this step.
    pub layout: Option<SelectListLayoutOptions>,
}

/// Options configuring [`SteppedSubmenu`].
#[derive(Clone, Default)]
pub struct SteppedSubmenuOptions {
    /// Step index (`0`-based) to start on.
    pub start_at_step: usize,
    /// Initial context values for skipped steps.
    pub initial_context: StepContext,
    /// Loop back to step 0 after completing the final step instead of cancelling.
    pub loop_on_complete: bool,
}

type StepCompleteCallback = Box<dyn FnMut(StepContext)>;
type StepCancelCallback = Box<dyn FnMut()>;

struct SteppedInner {
    steps: Vec<SteppedSubmenuStep>,
    on_complete: StepCompleteCallback,
    on_cancel: StepCancelCallback,
    opts: SteppedSubmenuOptions,
    active_component: Option<SharedComponent>,
    context: StepContext,
}

/// Multi-step submenu built on top of [`SelectSubmenu`].
pub struct SteppedSubmenu {
    inner: Rc<RefCell<SteppedInner>>,
}

impl SteppedSubmenu {
    /// Creates a new stepped submenu starting at `opts.start_at_step`.
    #[must_use]
    pub fn new(
        steps: Vec<SteppedSubmenuStep>,
        on_complete: StepCompleteCallback,
        on_cancel: StepCancelCallback,
        opts: SteppedSubmenuOptions,
    ) -> Self {
        let context = opts.initial_context.clone();
        let start = opts.start_at_step;
        let inner = Rc::new(RefCell::new(SteppedInner {
            steps,
            on_complete,
            on_cancel,
            opts,
            active_component: None,
            context,
        }));
        let active = build_step(&inner, start);
        inner.borrow_mut().active_component = Some(active);
        Self { inner }
    }
}

fn build_step(inner_rc: &Rc<RefCell<SteppedInner>>, step_index: usize) -> SharedComponent {
    let (step, total, title, desc, items, preselect) = {
        let guard = inner_rc.borrow();
        let total = guard.steps.len();
        let step = guard.steps[step_index].clone();
        let step_label = if total > 1 {
            format!("Step {}/{total} · ", step_index + 1)
        } else {
            String::new()
        };
        let title = (step.title)(&guard.context);
        let desc = format!("{step_label}{}", (step.description)(&guard.context));
        let items = (step.options)(&guard.context);
        let preselect = step
            .preselect
            .as_ref()
            .and_then(|f| f(&guard.context))
            .unwrap_or_default();
        (step, total, title, desc, items, preselect)
    };

    let select_inner = Rc::clone(inner_rc);
    let step_key_select = step.key.clone();
    let cancel_inner = Rc::clone(inner_rc);
    let step_key_cancel = step.key;

    let submenu = SelectSubmenu::new(
        &title,
        &desc,
        items,
        &preselect,
        SelectSubmenuCallbacks {
            on_select: Box::new(move |value: &str| {
                let next_action = {
                    let mut guard = select_inner.borrow_mut();
                    guard
                        .context
                        .insert(step_key_select.clone(), value.to_owned());
                    if step_index + 1 < total {
                        Some((step_index + 1, false))
                    } else {
                        let snapshot = guard.context.clone();
                        (guard.on_complete)(snapshot);
                        if guard.opts.loop_on_complete {
                            guard.context.clear();
                            Some((0, true))
                        } else {
                            (guard.on_cancel)();
                            None
                        }
                    }
                };
                if let Some((next_idx, _)) = next_action {
                    let comp = build_step(&select_inner, next_idx);
                    select_inner.borrow_mut().active_component = Some(comp);
                }
            }),
            on_cancel: Box::new(move || {
                if step_index > 0 {
                    cancel_inner.borrow_mut().context.remove(&step_key_cancel);
                    let comp = build_step(&cancel_inner, step_index - 1);
                    cancel_inner.borrow_mut().active_component = Some(comp);
                } else {
                    (cancel_inner.borrow_mut().on_cancel)();
                }
            }),
            on_selection_change: None,
        },
        SelectSubmenuOptions {
            searchable: step.searchable,
            layout: step.layout,
        },
    );

    Rc::new(RefCell::new(submenu))
}

impl Component for SteppedSubmenu {
    fn render(&self, width: usize) -> Vec<String> {
        self.inner
            .borrow()
            .active_component
            .as_ref()
            .map(|c| c.borrow().render(width))
            .unwrap_or_default()
    }

    fn handle_input(&mut self, data: &str) {
        let comp = self.inner.borrow().active_component.clone();
        if let Some(c) = comp {
            c.borrow_mut().handle_input(data);
        }
    }

    fn invalidate(&mut self) {
        let comp = self.inner.borrow().active_component.clone();
        if let Some(c) = comp {
            c.borrow_mut().invalidate();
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

    #[test]
    fn select_submenu_fuzzy_filters_and_selects() {
        let selected = Rc::new(RefCell::new(String::new()));
        let selected_ref = Rc::clone(&selected);
        let mut submenu = SelectSubmenu::new(
            "Model",
            "Choose a model",
            vec![
                SelectItem {
                    value: "claude".to_owned(),
                    label: "claude".to_owned(),
                    description: None,
                },
                SelectItem {
                    value: "gemini".to_owned(),
                    label: "gemini".to_owned(),
                    description: None,
                },
            ],
            "claude",
            SelectSubmenuCallbacks {
                on_select: Box::new(move |val| *selected_ref.borrow_mut() = val.to_owned()),
                on_cancel: Box::new(|| {}),
                on_selection_change: None,
            },
            SelectSubmenuOptions {
                searchable: true,
                layout: None,
            },
        );
        submenu.handle_input("gem");
        submenu.handle_input("\r");
        assert_eq!(*selected.borrow(), "gemini");
    }

    #[test]
    fn stepped_submenu_advances_and_loops() {
        let completed = Rc::new(Cell::new(0usize));
        let completed_flag = Rc::clone(&completed);
        let mut stepped = SteppedSubmenu::new(
            vec![
                SteppedSubmenuStep {
                    key: "first".to_owned(),
                    title: Rc::new(|_| "Step 1".to_owned()),
                    description: Rc::new(|_| "Pick first".to_owned()),
                    options: Rc::new(|_| {
                        vec![SelectItem {
                            value: "one".to_owned(),
                            label: "one".to_owned(),
                            description: None,
                        }]
                    }),
                    preselect: None,
                    searchable: false,
                    layout: None,
                },
                SteppedSubmenuStep {
                    key: "second".to_owned(),
                    title: Rc::new(|_| "Step 2".to_owned()),
                    description: Rc::new(|_| "Pick second".to_owned()),
                    options: Rc::new(|_| {
                        vec![SelectItem {
                            value: "two".to_owned(),
                            label: "two".to_owned(),
                            description: None,
                        }]
                    }),
                    preselect: None,
                    searchable: false,
                    layout: None,
                },
            ],
            Box::new(move |ctx| {
                assert_eq!(ctx.get("first").map(String::as_str), Some("one"));
                assert_eq!(ctx.get("second").map(String::as_str), Some("two"));
                completed_flag.set(completed_flag.get() + 1);
            }),
            Box::new(|| {}),
            SteppedSubmenuOptions {
                loop_on_complete: true,
                ..SteppedSubmenuOptions::default()
            },
        );
        stepped.handle_input("\r");
        stepped.handle_input("\r");
        assert_eq!(completed.get(), 1);
        assert!(stepped.render(80).join("\n").contains("Step 1/2"));
    }
}
