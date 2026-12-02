// The coding agent's keybinding table, its config file, and the migration that reads old names.
//
// `core/keybindings.ts`. The TUI owns the binding *model* — [`dpi_tui::keybindings::KeybindingsManager`],
// the identifiers in [`dpi_tui::keys`], `TUI_KEYBINDINGS` as [`dpi_tui::keybindings::tui_keybindings`]
// — and this module adds exactly what the agent owns: the app's own actions, the four TUI defaults
// that differ on Windows/WSL, the `keybindings.json` file, and the legacy-name migration.
//
// ## What is platform-dependent, and why it is a parameter
//
// Four TUI defaults and five app defaults differ by host: `process.platform` decides `tui.editor.undo`
// and `app.tree.foldOrUp`/`app.tree.unfoldOrDown` and `app.suspend`, and `useWindowsKeybindings` —
// `win32`, or `linux` under WSL — decides `app.model.cycleBackward`, `app.message.followUp`,
// `app.message.dequeue`, `app.clipboard.pasteImage` and three `tui.altScreen.*` entries. The original
// reads both at module load into a constant; a library must not read them, so
// [`crate::core::keybindings::keybindings`] takes [`NodePlatform`] and the environment, as
// [`crate::utils::paths`] takes [`crate::utils::paths::PathPlatform`].
//
// ## The schema rule
//
// `toKeybindingsConfig` drops a value that `KeybindingValueSchema` rejects, which is
// `core/key-id-schema.ts`'s `KeyIdSchema` — a string of at most four distinct modifiers and exactly
// one base key, or a list of such strings. That module builds a typebox schema and is excluded from
// the crate, so the rule it encodes is [`keybinding_value_is_valid`] here, verified against the real
// schema by the oracle.
//
// ## The resolved shape
//
// `getResolvedBindings` writes a single key as a bare string and several as a list. The port's
// [`dpi_tui::keybindings::KeybindingsConfig`] always holds a list — the TUI manager's model — so a
// caller that reads `get_effective_config` sees `vec![one]` where the original sees `one`. Every
// consumer in the package normalizes with `Array.isArray(keys) ? keys : [keys]`, which is what a list
// already is.

use dpi_ai_core::{JsonObject, JsonValue};
use dpi_tui::keybindings::{
    Keybinding, KeybindingDefinition, KeybindingDefinitions, KeybindingsConfig,
    KeybindingsManager as TuiKeybindingsManager, tui_keybindings,
};
use dpi_tui::keys::KeyId;

use crate::resolve_config_value::EnvValues;

/// `process.platform`, as far as the default tables read it.
///
/// The tables distinguish three hosts — `darwin`, `linux` and `win32` — and treat everything else the
/// same way, which is why `aix`, `freebsd`, `android` and the rest share [`NodePlatform::Other`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodePlatform {
    /// `darwin`: `option` key names, and the tree's left/right order.
    Darwin,
    /// `linux`, including WSL.
    Linux,
    /// `win32`.
    Win32,
    /// Every other `process.platform`, which none of the defaults distinguish.
    Other,
}

impl NodePlatform {
    /// The platform a `process.platform` string names.
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        match name {
            "darwin" => NodePlatform::Darwin,
            "linux" => NodePlatform::Linux,
            "win32" => NodePlatform::Win32,
            _ => NodePlatform::Other,
        }
    }
}

/// `useWindowsKeybindings`: whether the Windows keybindings apply.
///
/// `win32`, or `linux` when the environment says this is WSL. A WSL environment reports `linux`, but
/// the Windows shortcuts are the ones its keyboard can produce.
#[must_use]
pub fn use_windows_keybindings(platform: NodePlatform, env: &EnvValues) -> bool {
    platform == NodePlatform::Win32
        || (platform == NodePlatform::Linux
            && (has_environment_value(env, "WSL_DISTRO_NAME")
                || has_environment_value(env, "WSL_INTEROP")))
}

/// Whether the environment has a non-empty value, which is the original's `Boolean(env.X)`.
fn has_environment_value(env: &EnvValues, key: &str) -> bool {
    env.get(key).is_some_and(|value| !value.is_empty())
}

/// One default binding: an id, its keys, and the description settings shows.
fn definition(id: &str, keys: &[&str], description: &str) -> (Keybinding, KeybindingDefinition) {
    (
        id.to_owned(),
        KeybindingDefinition {
            default_keys: keys
                .iter()
                .map(|key| KeyId::parse(key).expect("literal default key is valid"))
                .collect(),
            description: Some(description.to_owned()),
        },
    )
}

/// `AppKeybinding`'s members, in the table's order.
///
/// The original types this as `keyof typeof APP_KEYBINDINGS`; a Rust caller wants the names as data,
/// which is also what a test can compare the built table against.
pub const APP_KEYBINDING_IDS: &[&str] = &[
    "app.interrupt",
    "app.clear",
    "app.exit",
    "app.suspend",
    "app.thinking.cycle",
    "app.thinking.save",
    "app.model.cycleForward",
    "app.model.cycleBackward",
    "app.model.select",
    "app.tools.expand",
    "app.thinking.toggle",
    "app.session.toggleNamedFilter",
    "app.editor.external",
    "app.message.copy",
    "app.message.followUp",
    "app.message.dequeue",
    "app.clipboard.pasteImage",
    "app.session.new",
    "app.session.tree",
    "app.session.fork",
    "app.session.resume",
    "app.tree.foldOrUp",
    "app.tree.unfoldOrDown",
    "app.tree.editLabel",
    "app.tree.toggleLabelTimestamp",
    "app.session.togglePath",
    "app.session.toggleSort",
    "app.session.rename",
    "app.session.delete",
    "app.session.deleteNoninvasive",
    "app.models.save",
    "app.models.enableAll",
    "app.models.clearAll",
    "app.models.toggleProvider",
    "app.models.reorderUp",
    "app.models.reorderDown",
    "app.tree.filter.default",
    "app.tree.filter.noTools",
    "app.tree.filter.userOnly",
    "app.tree.filter.labeledOnly",
    "app.tree.filter.all",
    "app.tree.filter.cycleForward",
    "app.tree.filter.cycleBackward",
];

/// `APP_KEYBINDINGS`: the agent's own actions, with the host's defaults.
///
/// The order is the table's declaration order, which the resolved config and the config file both
/// follow.
#[must_use]
pub fn app_keybindings(platform: NodePlatform, env: &EnvValues) -> KeybindingDefinitions {
    let windows = use_windows_keybindings(platform, env);
    vec![
        definition("app.interrupt", &["escape"], "Cancel or abort"),
        definition("app.clear", &["ctrl+c"], "Clear editor"),
        definition("app.exit", &["ctrl+d"], "Exit when editor is empty"),
        definition(
            "app.suspend",
            if platform == NodePlatform::Win32 {
                &[]
            } else {
                &["ctrl+z"]
            },
            "Suspend to background",
        ),
        definition("app.thinking.cycle", &["shift+tab"], "Cycle thinking level"),
        definition("app.thinking.save", &["ctrl+s"], "Save thinking level"),
        definition("app.model.cycleForward", &["ctrl+p"], "Cycle to next model"),
        definition(
            "app.model.cycleBackward",
            if windows {
                &["alt+p"]
            } else {
                &["shift+ctrl+p"]
            },
            "Cycle to previous model",
        ),
        definition("app.model.select", &["ctrl+l"], "Open model selector"),
        definition("app.tools.expand", &["ctrl+o"], "Toggle tool output"),
        definition("app.thinking.toggle", &["ctrl+t"], "Toggle thinking blocks"),
        definition(
            "app.session.toggleNamedFilter",
            &["ctrl+n"],
            "Toggle named session filter",
        ),
        definition("app.editor.external", &["ctrl+g"], "Open external editor"),
        definition(
            "app.message.copy",
            &["ctrl+x"],
            "Copy selection or last assistant message",
        ),
        definition(
            "app.message.followUp",
            if windows { &["ctrl+q"] } else { &["alt+enter"] },
            "Queue follow-up message",
        ),
        definition(
            "app.message.dequeue",
            if windows { &["alt+q"] } else { &["alt+up"] },
            "Restore queued messages",
        ),
        definition(
            "app.clipboard.pasteImage",
            if windows {
                &["alt+v", "ctrl+v"]
            } else {
                &["ctrl+v"]
            },
            "Paste files on macOS, images, or text from clipboard",
        ),
        definition("app.session.new", &[], "Start a new session"),
        definition("app.session.tree", &[], "Open session tree"),
        definition("app.session.fork", &[], "Fork current session"),
        definition("app.session.resume", &[], "Resume a session"),
        definition(
            "app.tree.foldOrUp",
            if platform == NodePlatform::Darwin {
                &["alt+left", "ctrl+left"]
            } else {
                &["ctrl+left", "alt+left"]
            },
            "Fold tree branch or move up",
        ),
        definition(
            "app.tree.unfoldOrDown",
            if platform == NodePlatform::Darwin {
                &["alt+right", "ctrl+right"]
            } else {
                &["ctrl+right", "alt+right"]
            },
            "Unfold tree branch or move down",
        ),
        definition("app.tree.editLabel", &["shift+l"], "Edit tree label"),
        definition(
            "app.tree.toggleLabelTimestamp",
            &["shift+t"],
            "Toggle tree label timestamps",
        ),
        definition(
            "app.session.togglePath",
            &["ctrl+p"],
            "Toggle session path display",
        ),
        definition(
            "app.session.toggleSort",
            &["ctrl+s"],
            "Toggle session sort mode",
        ),
        definition("app.session.rename", &["ctrl+r"], "Rename session"),
        definition("app.session.delete", &["ctrl+d"], "Delete session"),
        definition(
            "app.session.deleteNoninvasive",
            &["ctrl+backspace"],
            "Delete session when query is empty",
        ),
        definition("app.models.save", &["ctrl+s"], "Save model selection"),
        definition("app.models.enableAll", &["ctrl+a"], "Enable all models"),
        definition("app.models.clearAll", &["ctrl+x"], "Clear all models"),
        definition(
            "app.models.toggleProvider",
            &["ctrl+p"],
            "Toggle all models for provider",
        ),
        definition(
            "app.models.reorderUp",
            &["alt+up"],
            "Move model up in order",
        ),
        definition(
            "app.models.reorderDown",
            &["alt+down"],
            "Move model down in order",
        ),
        definition(
            "app.tree.filter.default",
            &["ctrl+d"],
            "Tree filter: default view",
        ),
        definition(
            "app.tree.filter.noTools",
            &["ctrl+t"],
            "Tree filter: hide tool results",
        ),
        definition(
            "app.tree.filter.userOnly",
            &["ctrl+u"],
            "Tree filter: user messages only",
        ),
        definition(
            "app.tree.filter.labeledOnly",
            &["ctrl+l"],
            "Tree filter: labeled entries only",
        ),
        definition(
            "app.tree.filter.all",
            &["ctrl+a"],
            "Tree filter: show all entries",
        ),
        definition(
            "app.tree.filter.cycleForward",
            &["ctrl+o"],
            "Tree filter: cycle forward",
        ),
        definition(
            "app.tree.filter.cycleBackward",
            &["shift+ctrl+o"],
            "Tree filter: cycle backward",
        ),
    ]
}

/// `KEYBINDINGS`: the TUI table with this package's four overrides, then the app's actions.
///
/// An override replaces a definition's keys in place — a JavaScript object spread followed by an
/// assignment to an existing key keeps its position — so `tui.editor.undo` stays where the TUI put it.
#[must_use]
pub fn keybindings(platform: NodePlatform, env: &EnvValues) -> KeybindingDefinitions {
    let windows = use_windows_keybindings(platform, env);
    let mut table = tui_keybindings();
    for (id, definition) in &mut table {
        let override_keys: Option<Vec<&str>> = match id.as_str() {
            "tui.editor.undo" => Some(vec![if platform == NodePlatform::Win32 {
                "ctrl+z"
            } else if windows {
                "alt+z"
            } else {
                "ctrl+-"
            }]),
            "tui.altScreen.previousPrompt" => Some(if windows {
                vec!["ctrl+up"]
            } else {
                vec!["ctrl+shift+up", "ctrl+up"]
            }),
            "tui.altScreen.nextPrompt" => Some(if windows {
                vec!["ctrl+down"]
            } else {
                vec!["ctrl+shift+down", "ctrl+down"]
            }),
            "tui.altScreen.search" => Some(vec![if windows { "ctrl+f" } else { "ctrl+shift+f" }]),
            _ => None,
        };
        if let Some(keys) = override_keys {
            definition.default_keys = keys
                .iter()
                .map(|key| KeyId::parse(key).expect("literal default key is valid"))
                .collect();
        }
    }
    table.extend(app_keybindings(platform, env));
    table
}

/// Every binding id the table holds, in table order.
///
/// The order does not depend on the host — only the defaults do — so the config file can be ordered
/// without a platform, which is what `orderKeybindingsConfig` does.
#[must_use]
pub fn keybinding_ids() -> Vec<Keybinding> {
    let mut ids: Vec<Keybinding> = tui_keybindings().into_iter().map(|(id, _)| id).collect();
    ids.extend(APP_KEYBINDING_IDS.iter().map(|id| (*id).to_owned()));
    ids
}

/// `KEYBINDING_NAME_MIGRATIONS`: the pre-namespaced names a config file may still use.
pub const KEYBINDING_NAME_MIGRATIONS: &[(&str, &str)] = &[
    ("cursorUp", "tui.editor.cursorUp"),
    ("cursorDown", "tui.editor.cursorDown"),
    ("cursorLeft", "tui.editor.cursorLeft"),
    ("cursorRight", "tui.editor.cursorRight"),
    ("cursorWordLeft", "tui.editor.cursorWordLeft"),
    ("cursorWordRight", "tui.editor.cursorWordRight"),
    ("cursorLineStart", "tui.editor.cursorLineStart"),
    ("cursorLineEnd", "tui.editor.cursorLineEnd"),
    ("jumpForward", "tui.editor.jumpForward"),
    ("jumpBackward", "tui.editor.jumpBackward"),
    ("pageUp", "tui.editor.pageUp"),
    ("pageDown", "tui.editor.pageDown"),
    ("deleteCharBackward", "tui.editor.deleteCharBackward"),
    ("deleteCharForward", "tui.editor.deleteCharForward"),
    ("deleteWordBackward", "tui.editor.deleteWordBackward"),
    ("deleteWordForward", "tui.editor.deleteWordForward"),
    ("deleteToLineStart", "tui.editor.deleteToLineStart"),
    ("deleteToLineEnd", "tui.editor.deleteToLineEnd"),
    ("yank", "tui.editor.yank"),
    ("yankPop", "tui.editor.yankPop"),
    ("undo", "tui.editor.undo"),
    ("newLine", "tui.input.newLine"),
    ("submit", "tui.input.submit"),
    ("tab", "tui.input.tab"),
    ("copy", "tui.input.copy"),
    ("selectUp", "tui.select.up"),
    ("selectDown", "tui.select.down"),
    ("selectPageUp", "tui.select.pageUp"),
    ("selectPageDown", "tui.select.pageDown"),
    ("selectConfirm", "tui.select.confirm"),
    ("selectCancel", "tui.select.cancel"),
    ("interrupt", "app.interrupt"),
    ("clear", "app.clear"),
    ("exit", "app.exit"),
    ("suspend", "app.suspend"),
    ("cycleThinkingLevel", "app.thinking.cycle"),
    ("cycleModelForward", "app.model.cycleForward"),
    ("cycleModelBackward", "app.model.cycleBackward"),
    ("selectModel", "app.model.select"),
    ("expandTools", "app.tools.expand"),
    ("toggleThinking", "app.thinking.toggle"),
    ("toggleSessionNamedFilter", "app.session.toggleNamedFilter"),
    ("externalEditor", "app.editor.external"),
    ("followUp", "app.message.followUp"),
    ("dequeue", "app.message.dequeue"),
    ("pasteImage", "app.clipboard.pasteImage"),
    ("newSession", "app.session.new"),
    ("tree", "app.session.tree"),
    ("fork", "app.session.fork"),
    ("resume", "app.session.resume"),
    ("treeFoldOrUp", "app.tree.foldOrUp"),
    ("treeUnfoldOrDown", "app.tree.unfoldOrDown"),
    ("treeEditLabel", "app.tree.editLabel"),
    ("treeToggleLabelTimestamp", "app.tree.toggleLabelTimestamp"),
    ("toggleSessionPath", "app.session.togglePath"),
    ("toggleSessionSort", "app.session.toggleSort"),
    ("renameSession", "app.session.rename"),
    ("deleteSession", "app.session.delete"),
    ("deleteSessionNoninvasive", "app.session.deleteNoninvasive"),
];

/// The binding a legacy name maps to, `isLegacyKeybindingName`'s lookup.
#[must_use]
pub fn legacy_keybinding_name(name: &str) -> Option<&'static str> {
    KEYBINDING_NAME_MIGRATIONS
        .iter()
        .find(|(legacy, _)| *legacy == name)
        .map(|(_, current)| *current)
}

/// `migrateKeybindingsConfig`'s answer: the reordered config and whether anything was renamed.
#[derive(Clone, Debug, PartialEq)]
pub struct MigratedKeybindingsConfig {
    /// The config with legacy names renamed and the table's order applied.
    pub config: Vec<(String, JsonValue)>,
    /// Whether a name was renamed or a legacy entry dropped in favour of its current spelling.
    pub migrated: bool,
}

/// `migrateKeybindingsConfig`: rename legacy names, keeping a current spelling that is also present.
///
/// A legacy entry is dropped when the same file already names the current binding, and that drop
/// counts as a migration, so the file is rewritten with one spelling of each action.
#[must_use]
pub fn migrate_keybindings_config(raw: &[(String, JsonValue)]) -> MigratedKeybindingsConfig {
    let mut config: Vec<(String, JsonValue)> = Vec::new();
    let mut migrated = false;
    for (key, value) in raw {
        let next_key = match legacy_keybinding_name(key) {
            Some(current) => current,
            None => key.as_str(),
        };
        if next_key != key {
            migrated = true;
        }
        if next_key != key && raw.iter().any(|(name, _)| name == next_key) {
            migrated = true;
            continue;
        }
        match config.iter_mut().find(|(name, _)| name == next_key) {
            Some((_, existing)) => *existing = value.clone(),
            None => config.push((next_key.to_owned(), value.clone())),
        }
    }
    MigratedKeybindingsConfig {
        config: order_keybindings_config(config),
        migrated,
    }
}

/// `orderKeybindingsConfig`: the table's bindings in table order, then everything else sorted.
///
/// The sort is `Array.prototype.sort`'s default: by UTF-16 code unit, which differs from byte order
/// for a non-BMP character.
#[must_use]
pub fn order_keybindings_config(config: Vec<(String, JsonValue)>) -> Vec<(String, JsonValue)> {
    let ids = keybinding_ids();
    let mut ordered: Vec<(String, JsonValue)> = Vec::new();
    for id in ids {
        if let Some((_, value)) = config.iter().find(|(name, _)| *name == id) {
            ordered.push((id, value.clone()));
        }
    }
    let mut extras: Vec<(String, JsonValue)> = config
        .into_iter()
        .filter(|(name, _)| !ordered.iter().any(|(known, _)| known == name))
        .collect();
    extras.sort_by(|(left, _), (right, _)| {
        left.encode_utf16()
            .collect::<Vec<u16>>()
            .cmp(&right.encode_utf16().collect::<Vec<u16>>())
    });
    ordered.extend(extras);
    ordered
}

/// `KeyIdSchema`'s base keys: `Object.values(Key)`'s string members, in that order.
const BASE_KEYS: &[&str] = &[
    "escape",
    "esc",
    "enter",
    "return",
    "tab",
    "space",
    "backspace",
    "delete",
    "insert",
    "clear",
    "home",
    "end",
    "pageUp",
    "pageDown",
    "up",
    "down",
    "left",
    "right",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
    "`",
    "-",
    "=",
    "[",
    "]",
    "\\",
    ";",
    "'",
    ",",
    ".",
    "/",
    "!",
    "@",
    "#",
    "$",
    "%",
    "^",
    "&",
    "*",
    "(",
    ")",
    "_",
    "+",
    "|",
    "~",
    "{",
    "}",
    ":",
    "<",
    ">",
    "?",
];

/// The modifiers `KeyIdSchema` accepts, in the order its pattern lists them.
const MODIFIER_NAMES: &[&str] = &["ctrl", "shift", "alt", "super"];

/// `KeyIdSchema`'s pattern for one identifier.
///
/// `^(?!(?:.*ctrl\+.*ctrl\+|…))(?:(?:ctrl|shift|alt|super)\+){0,4}BASE$`, case-sensitively: a base key
/// is one of [`BASE_KEYS`], which include `pageUp` and the symbols, or a single `[a-z0-9]`. The
/// negative lookahead rejects a repeated modifier, which is why each may appear at most once.
#[must_use]
pub fn is_valid_key_id(text: &str) -> bool {
    let mut rest = text;
    let mut seen: Vec<&str> = Vec::new();
    while seen.len() < 4 {
        let Some((name, after)) = MODIFIER_NAMES.iter().find_map(|name| {
            rest.strip_prefix(name)
                .and_then(|after| after.strip_prefix('+'))
                .map(|after| (*name, after))
        }) else {
            break;
        };
        if seen.contains(&name) {
            return false;
        }
        seen.push(name);
        rest = after;
    }
    is_base_key(rest)
}

/// Whether the text is exactly one base key: a single `[a-z0-9]`, or one of [`BASE_KEYS`] —
/// which include the one-character symbols (`+`, `` ` ``, `-`, …).
fn is_base_key(text: &str) -> bool {
    BASE_KEYS.contains(&text) || {
        let mut characters = text.chars();
        matches!((characters.next(), characters.next()), (Some(character), None)
                if character.is_ascii_lowercase() || character.is_ascii_digit())
    }
}

/// `KeybindingValueSchema`'s check: one key id, or a list of them.
#[must_use]
pub fn keybinding_value_is_valid(value: &JsonValue) -> bool {
    match value {
        JsonValue::String(text) => is_valid_key_id(text),
        JsonValue::Array(items) => items.iter().all(|item| match item {
            JsonValue::String(text) => is_valid_key_id(text),
            _ => false,
        }),
        _ => false,
    }
}

/// `toKeybindingsConfig`: drop `$schema` and every value the schema rejects.
///
/// The values are converted to the TUI's [`KeybindingsConfig`], which holds a list per binding: a
/// single key becomes a one-element list, as `normalizeKeys` would make it.
#[must_use]
pub fn to_keybindings_config(value: &[(String, JsonValue)]) -> KeybindingsConfig {
    let mut config: KeybindingsConfig = Vec::new();
    for (key, binding) in value {
        if key == "$schema" || !keybinding_value_is_valid(binding) {
            continue;
        }
        let texts: Vec<&String> = match binding {
            JsonValue::String(text) => vec![text],
            JsonValue::Array(items) => items
                .iter()
                .filter_map(|item| match item {
                    JsonValue::String(text) => Some(text),
                    _ => None,
                })
                .collect(),
            _ => continue,
        };
        config.push((
            key.clone(),
            texts
                .iter()
                .map(|text| KeyId::parse(text).expect("a schema-valid key id parses"))
                .collect(),
        ));
    }
    config
}

/// `loadRawConfig`: the file as a JSON value, or `None` when it is absent or not an object.
///
/// An array passes the original's `typeof parsed === "object"` test, so it is returned too; its index
/// keys become binding names, which the schema then rejects. That is the original's behaviour and the
/// oracle records it rather than smoothing it over.
#[must_use]
pub fn load_raw_config(path: &str) -> Option<JsonValue> {
    let text = std::fs::read_to_string(path).ok()?;
    match JsonValue::parse(crate::text::strip_bom(&text)).ok()? {
        parsed @ (JsonValue::Object(_) | JsonValue::Array(_)) => Some(parsed),
        _ => None,
    }
}

/// `loadFromFile`: the usable user bindings in a config file, empty when there is none.
#[must_use]
pub fn load_user_bindings(path: &str) -> KeybindingsConfig {
    let Some(raw) = load_raw_config(path) else {
        return Vec::new();
    };
    to_keybindings_config(&migrate_keybindings_config(&raw_entries(&raw)).config)
}

/// One JSON object's entries in JavaScript property order, and an array's as index keys.
///
/// `Object.entries` is what both the migration and the schema filter walk, and it sees an array's
/// indices as string keys.
fn raw_entries(value: &JsonValue) -> Vec<(String, JsonValue)> {
    match value {
        JsonValue::Object(object) => ordered_entries(object),
        JsonValue::Array(items) => {
            let object: JsonObject = items
                .iter()
                .enumerate()
                .map(|(index, item)| (index.to_string(), item.clone()))
                .collect();
            ordered_entries(&object)
        }
        _ => Vec::new(),
    }
}

/// A [`JsonObject`]'s entries in `Object.entries` order.
fn ordered_entries(object: &JsonObject) -> Vec<(String, JsonValue)> {
    object
        .iter_in_property_order()
        .map(|(name, value)| (name.to_owned(), value.clone()))
        .collect()
}

/// The coding agent's `KeybindingsManager`: the TUI manager plus a config file.
///
/// The original subclasses `@earendil-works/pi-tui`'s manager; Rust has no subclassing, so this holds
/// one and forwards the six methods a caller uses. `create` and `reload` are this module's own: they
/// read `keybindings.json` beside the agent directory.
#[derive(Clone, Debug)]
pub struct KeybindingsManager {
    inner: TuiKeybindingsManager,
    config_path: Option<String>,
}

impl KeybindingsManager {
    /// A manager over `KEYBINDINGS` and the given user bindings.
    #[must_use]
    pub fn new(
        platform: NodePlatform,
        env: &EnvValues,
        user_bindings: KeybindingsConfig,
        config_path: Option<String>,
    ) -> Self {
        Self {
            inner: TuiKeybindingsManager::new(keybindings(platform, env), user_bindings),
            config_path,
        }
    }

    /// `KeybindingsManager.create`: the agent directory's `keybindings.json`, and its bindings.
    ///
    /// The original defaults `agentDir` to `getAgentDir()`. That is [`crate::config::get_agent_dir`],
    /// which needs a [`crate::config::PackageInfo`], so the directory is the caller's.
    #[must_use]
    pub fn create(platform: NodePlatform, env: &EnvValues, agent_dir: &str) -> Self {
        let config_path = format!("{agent_dir}/keybindings.json");
        let user_bindings = load_user_bindings(&config_path);
        Self::new(platform, env, user_bindings, Some(config_path))
    }

    /// `reload`: re-read the config file. A manager built without one keeps its bindings.
    pub fn reload(&mut self) {
        if let Some(path) = &self.config_path {
            self.inner.set_user_bindings(load_user_bindings(path));
        }
    }

    /// The config file this manager reloads, when it has one.
    #[must_use]
    pub fn config_path(&self) -> Option<&str> {
        self.config_path.as_deref()
    }

    /// `getEffectiveConfig`: every binding's resolved keys, in table order.
    #[must_use]
    pub fn get_effective_config(&self) -> KeybindingsConfig {
        self.inner.get_resolved_bindings()
    }

    /// Whether raw input triggers the action, as `matches` on the TUI manager.
    #[must_use]
    pub fn matches(&self, data: &str, keybinding: &str) -> bool {
        self.inner.matches(data, keybinding)
    }

    /// The keys bound to an action, as `getKeys` on the TUI manager.
    #[must_use]
    pub fn get_keys(&self, keybinding: &str) -> Vec<KeyId> {
        self.inner.get_keys(keybinding)
    }

    /// An action's default keys and description, as `getDefinition` on the TUI manager.
    #[must_use]
    pub fn get_definition(&self, keybinding: &str) -> Option<&KeybindingDefinition> {
        self.inner.get_definition(keybinding)
    }

    /// The keys two user bindings both claim, as `getConflicts` on the TUI manager.
    #[must_use]
    pub fn get_conflicts(&self) -> Vec<dpi_tui::keybindings::KeybindingConflict> {
        self.inner.get_conflicts()
    }

    /// Replace the user bindings and re-resolve, as `setUserBindings` on the TUI manager.
    pub fn set_user_bindings(&mut self, user_bindings: KeybindingsConfig) {
        self.inner.set_user_bindings(user_bindings);
    }

    /// The configured user bindings, as `getUserBindings` on the TUI manager.
    #[must_use]
    pub fn get_user_bindings(&self) -> KeybindingsConfig {
        self.inner.get_user_bindings()
    }

    /// Every binding's resolved keys, as `getResolvedBindings` on the TUI manager.
    #[must_use]
    pub fn get_resolved_bindings(&self) -> KeybindingsConfig {
        self.inner.get_resolved_bindings()
    }
}
