// The configurable keybinding registry, ported from packages/tui/src/keybindings.ts.
//
// A binding id (`tui.editor.cursorLeft`) names an action; its keys are the identifiers from
// `keys.rs` that trigger it. The manager resolves the default table against user configuration,
// reports conflicts where two actions claim the same key, and answers `matches` for a raw input.
//
// The original is one module-level `let globalKeybindings` with `getKeybindings()` used everywhere.
// Here that lives in a thread-local `RefCell`, because a process-wide mutable static would need
// `unsafe` or a lock for a value only key-handling code touches, and a thread-local gives each
// test its own registry while a single-threaded program sees exactly the original's behaviour.

use crate::keys::{KeyId, matches_key};
use std::cell::RefCell;
use std::rc::Rc;

/// A binding id. The original types this as the keys of an interface downstream packages extend by
/// declaration merging, so an open string is the faithful representation, not an enum.
pub type Keybinding = String;

/// One action's default keys and the description shown in settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindingDefinition {
    /// Keys that trigger the action when the user configures nothing.
    pub default_keys: Vec<KeyId>,
    /// Human-readable label; the original allows omitting it.
    pub description: Option<String>,
}

/// The registry of known actions. Ordered, because the original resolves and reports bindings in
/// object insertion order.
pub type KeybindingDefinitions = Vec<(Keybinding, KeybindingDefinition)>;

/// User configuration: only the actions the user rebinds, each with its replacement keys.
///
/// An explicit `undefined` value in the original is indistinguishable from an absent entry (both
/// fall back to the defaults), so it simply does not appear here.
pub type KeybindingsConfig = Vec<(Keybinding, Vec<KeyId>)>;

/// Two or more actions that claim the same key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindingConflict {
    pub key: KeyId,
    pub keybindings: Vec<Keybinding>,
}

fn definition(id: &str, keys: &[&str], description: &str) -> (Keybinding, KeybindingDefinition) {
    (
        id.to_string(),
        KeybindingDefinition {
            default_keys: keys
                .iter()
                .map(|key| KeyId::parse(key).expect("literal default key is valid"))
                .collect(),
            description: Some(description.to_string()),
        },
    )
}

/// The default bindings of this crate, mirroring `TUI_KEYBINDINGS`.
///
/// `tui.altScreen.*` deliberately shadow the unmodified editor bindings in fullscreen mode.
pub fn tui_keybindings() -> KeybindingDefinitions {
    vec![
        definition("tui.editor.cursorUp", &["up"], "Move cursor up"),
        definition("tui.editor.cursorDown", &["down"], "Move cursor down"),
        definition(
            "tui.editor.historyPrevious",
            &[],
            "Select previous prompt history entry",
        ),
        definition(
            "tui.editor.historyNext",
            &[],
            "Select next prompt history entry",
        ),
        definition(
            "tui.editor.cursorLeft",
            &["left", "ctrl+b"],
            "Move cursor left",
        ),
        definition(
            "tui.editor.cursorRight",
            &["right", "ctrl+f"],
            "Move cursor right",
        ),
        definition(
            "tui.editor.cursorWordLeft",
            &["alt+left", "ctrl+left", "alt+b"],
            "Move cursor word left",
        ),
        definition(
            "tui.editor.cursorWordRight",
            &["alt+right", "ctrl+right", "alt+f"],
            "Move cursor word right",
        ),
        definition(
            "tui.editor.cursorLineStart",
            &["home", "ctrl+a"],
            "Move to line start",
        ),
        definition(
            "tui.editor.cursorLineEnd",
            &["end", "ctrl+e"],
            "Move to line end",
        ),
        definition(
            "tui.editor.jumpForward",
            &["ctrl+]"],
            "Jump forward to character",
        ),
        definition(
            "tui.editor.jumpBackward",
            &["ctrl+alt+]"],
            "Jump backward to character",
        ),
        definition("tui.editor.pageUp", &["pageUp", "ctrl+pageUp"], "Page up"),
        definition(
            "tui.editor.pageDown",
            &["pageDown", "ctrl+pageDown"],
            "Page down",
        ),
        definition(
            "tui.editor.deleteCharBackward",
            &["backspace"],
            "Delete character backward",
        ),
        definition(
            "tui.editor.deleteCharForward",
            &["delete", "ctrl+d"],
            "Delete character forward",
        ),
        definition(
            "tui.editor.deleteWordBackward",
            &["ctrl+w", "alt+backspace"],
            "Delete word backward",
        ),
        definition(
            "tui.editor.deleteWordForward",
            &["alt+d", "alt+delete"],
            "Delete word forward",
        ),
        definition(
            "tui.editor.deleteToLineStart",
            &["ctrl+u"],
            "Delete to line start",
        ),
        definition(
            "tui.editor.deleteToLineEnd",
            &["ctrl+k"],
            "Delete to line end",
        ),
        definition("tui.editor.yank", &["ctrl+y"], "Yank"),
        definition("tui.editor.yankPop", &["alt+y"], "Yank pop"),
        definition("tui.editor.undo", &["ctrl+-"], "Undo"),
        definition(
            "tui.input.newLine",
            &["shift+enter", "ctrl+j"],
            "Insert newline",
        ),
        definition("tui.input.submit", &["enter"], "Submit input"),
        definition("tui.input.tab", &["tab"], "Tab / autocomplete"),
        definition("tui.input.copy", &["ctrl+c"], "Copy selection"),
        definition("tui.select.up", &["up"], "Move selection up"),
        definition("tui.select.down", &["down"], "Move selection down"),
        definition("tui.select.pageUp", &["pageUp"], "Selection page up"),
        definition("tui.select.pageDown", &["pageDown"], "Selection page down"),
        definition("tui.select.confirm", &["enter"], "Confirm selection"),
        definition(
            "tui.select.cancel",
            &["escape", "ctrl+c"],
            "Cancel selection",
        ),
        definition(
            "tui.altScreen.pageUp",
            &["pageUp"],
            "Scroll viewport up one page",
        ),
        definition(
            "tui.altScreen.pageDown",
            &["pageDown"],
            "Scroll viewport down one page",
        ),
        definition(
            "tui.altScreen.halfPageUp",
            &[],
            "Scroll viewport up half a page",
        ),
        definition(
            "tui.altScreen.halfPageDown",
            &[],
            "Scroll viewport down half a page",
        ),
        definition("tui.altScreen.lineUp", &[], "Scroll viewport up one line"),
        definition(
            "tui.altScreen.lineDown",
            &[],
            "Scroll viewport down one line",
        ),
        definition(
            "tui.altScreen.previousPrompt",
            &["ctrl+shift+up", "ctrl+up"],
            "Jump to previous semantic prompt",
        ),
        definition(
            "tui.altScreen.nextPrompt",
            &["ctrl+shift+down", "ctrl+down"],
            "Jump to next semantic prompt",
        ),
        definition(
            "tui.altScreen.search",
            &["ctrl+shift+f"],
            "Search the primary scroll view",
        ),
        definition(
            "tui.altScreen.searchNext",
            &["enter", "ctrl+g"],
            "Select the next search match",
        ),
        definition(
            "tui.altScreen.searchPrevious",
            &["shift+enter", "ctrl+shift+g"],
            "Select the previous search match",
        ),
        definition(
            "tui.altScreen.searchClose",
            &["escape"],
            "Close transcript search",
        ),
        definition(
            "tui.altScreen.top",
            &["ctrl+home"],
            "Scroll viewport to top",
        ),
        definition(
            "tui.altScreen.bottom",
            &["ctrl+end"],
            "Scroll viewport to bottom",
        ),
    ]
}

/// Drop duplicate keys while keeping the first occurrence, as `normalizeKeys` does.
fn normalize_keys(keys: &[KeyId]) -> Vec<KeyId> {
    let mut out: Vec<KeyId> = Vec::with_capacity(keys.len());
    for key in keys {
        if !out.contains(key) {
            out.push(key.clone());
        }
    }
    out
}

/// Resolves a definitions table against user configuration.
#[derive(Debug, Clone)]
pub struct KeybindingsManager {
    definitions: KeybindingDefinitions,
    user_bindings: KeybindingsConfig,
    /// Resolved keys per action, in definitions order.
    keys_by_id: Vec<(Keybinding, Vec<KeyId>)>,
    conflicts: Vec<KeybindingConflict>,
}

impl KeybindingsManager {
    /// Build a manager from a definitions table and optional user configuration.
    pub fn new(definitions: KeybindingDefinitions, user_bindings: KeybindingsConfig) -> Self {
        let mut manager = Self {
            definitions,
            user_bindings,
            keys_by_id: Vec::new(),
            conflicts: Vec::new(),
        };
        manager.rebuild();
        manager
    }

    /// Build a manager with no user configuration.
    pub fn with_definitions(definitions: KeybindingDefinitions) -> Self {
        Self::new(definitions, Vec::new())
    }

    fn definition(&self, keybinding: &str) -> Option<&KeybindingDefinition> {
        self.definitions
            .iter()
            .find(|(id, _)| id == keybinding)
            .map(|(_, definition)| definition)
    }

    /// Recompute the resolved keys and the conflicts between user bindings.
    fn rebuild(&mut self) {
        self.keys_by_id.clear();
        self.conflicts.clear();

        // Conflicts are reported between user bindings only: a user rebinding that collides with a
        // default is not a conflict, because the rebinding wins.
        let mut user_claims: Vec<(KeyId, Vec<Keybinding>)> = Vec::new();
        for (keybinding, keys) in &self.user_bindings {
            if self.definition(keybinding).is_none() {
                continue;
            }
            for key in normalize_keys(keys) {
                match user_claims.iter_mut().find(|(claimed, _)| *claimed == key) {
                    Some((_, claimants)) => {
                        if !claimants.contains(keybinding) {
                            claimants.push(keybinding.clone());
                        }
                    }
                    None => user_claims.push((key, vec![keybinding.clone()])),
                }
            }
        }

        for (key, keybindings) in user_claims {
            if keybindings.len() > 1 {
                self.conflicts.push(KeybindingConflict { key, keybindings });
            }
        }

        for (id, definition) in &self.definitions {
            let keys = match self.user_bindings.iter().find(|(binding, _)| binding == id) {
                Some((_, keys)) => normalize_keys(keys),
                None => normalize_keys(&definition.default_keys),
            };
            self.keys_by_id.push((id.clone(), keys));
        }
    }

    /// Whether the raw input triggers the action. `false` for an unknown action.
    pub fn matches(&self, data: &str, keybinding: &str) -> bool {
        self.get_keys(keybinding)
            .iter()
            .any(|key| matches_key(data, key))
    }

    /// The keys currently bound to the action, empty when it is unbound or unknown.
    pub fn get_keys(&self, keybinding: &str) -> Vec<KeyId> {
        self.keys_by_id
            .iter()
            .find(|(id, _)| id == keybinding)
            .map(|(_, keys)| keys.clone())
            .unwrap_or_default()
    }

    /// The action's default keys and description, if the action is known.
    pub fn get_definition(&self, keybinding: &str) -> Option<&KeybindingDefinition> {
        self.definition(keybinding)
    }

    /// Keys claimed by more than one user binding, in user-configuration order.
    pub fn get_conflicts(&self) -> Vec<KeybindingConflict> {
        self.conflicts.clone()
    }

    /// Replace the user configuration and re-resolve every binding.
    pub fn set_user_bindings(&mut self, user_bindings: KeybindingsConfig) {
        self.user_bindings = user_bindings;
        self.rebuild();
    }

    /// The user configuration as configured.
    pub fn get_user_bindings(&self) -> KeybindingsConfig {
        self.user_bindings.clone()
    }

    /// Every action's resolved keys, in definitions order.
    pub fn get_resolved_bindings(&self) -> Vec<(Keybinding, Vec<KeyId>)> {
        self.keys_by_id.clone()
    }
}

thread_local! {
    /// The original's module-level `globalKeybindings`.
    static KEYBINDINGS: RefCell<Option<Rc<KeybindingsManager>>> = const { RefCell::new(None) };
}

/// Install the process keybindings. Call sites keep the `Rc` they get from `get_keybindings`, so a
/// later `set_user_bindings` on the installed manager is visible to them, as in the original.
pub fn set_keybindings(keybindings: Rc<KeybindingsManager>) {
    KEYBINDINGS.with(|slot| *slot.borrow_mut() = Some(keybindings));
}

/// The current keybindings, building the default table on first use.
///
/// The returned `Rc` is shared: mutating it through `set_user_bindings` affects every holder.
pub fn get_keybindings() -> Rc<KeybindingsManager> {
    KEYBINDINGS.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(Rc::new(KeybindingsManager::with_definitions(
                tui_keybindings(),
            )));
        }
        slot.as_ref().expect("just initialised").clone()
    })
}

/// The selection index after a `tui.select.pageUp`/`tui.select.pageDown` key, moved by `page_size`
/// and clamped to `0..item_count - 1`.
///
/// `None` when the input is not a selection page key. A page key on an empty list yields 0, so the
/// caller still has to check that the list has items before selecting.
pub fn get_select_page_index(
    keybindings: &KeybindingsManager,
    data: &str,
    selected_index: usize,
    item_count: usize,
    page_size: usize,
) -> Option<usize> {
    let direction: i64 = if keybindings.matches(data, "tui.select.pageUp") {
        -1
    } else if keybindings.matches(data, "tui.select.pageDown") {
        1
    } else {
        return None;
    };
    // i64 so the arithmetic cannot wrap before the clamp, matching the original's numbers.
    let moved = selected_index as i64 + direction * page_size as i64;
    let upper = item_count as i64 - 1;
    Some(moved.clamp(0, upper.max(0)) as usize)
}
