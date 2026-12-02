// Interactive session browser/resumer component, ported from
// `modes/interactive/components/session-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::components::input::{Input, InputOptions};
use dpi_tui::keybindings::{KeybindingsManager, get_keybindings};
use dpi_tui::transform::truncate_to_width;
use dpi_tui::width::visible_width;

use crate::modes::interactive::components::keybinding_hints::{key_hint_active, key_text};
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::components::session_selector_search::{
    NameFilter, SortMode, filter_and_sort_sessions, has_session_name,
};
use crate::modes::interactive::theme::theme::current_theme;
use crate::modes::interactive::theme::theme_controller::ThemeTuiHost;
use crate::session_manager::SessionInfo;
use crate::utils::paths::{
    PathPlatform, canonicalize_path, get_path_comparison_key, shorten_home_path,
};

const MAX_VISIBLE: usize = 10;

/// Active listing scope inside [`SessionSelectorComponent`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionScope {
    #[default]
    Current,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusTone {
    Info,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StatusMessage {
    tone: StatusTone,
    message: String,
}

fn current_platform() -> PathPlatform {
    if cfg!(windows) {
        PathPlatform::Windows
    } else {
        PathPlatform::Posix
    }
}

fn home_dir() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default()
}

fn session_path_key(path: &str) -> String {
    get_path_comparison_key(&canonicalize_path(path), current_platform())
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// Formats relative elapsed time from `modified_ms` in compact picker notation (`now`, `5m`, `3h`, ...).
#[must_use]
pub fn format_session_date(modified_ms: f64, now_millis: f64) -> String {
    let diff_ms = (now_millis - modified_ms).max(0.0);
    let diff_mins = (diff_ms / 60_000.0).floor() as i64;
    let diff_hours = (diff_ms / 3_600_000.0).floor() as i64;
    let diff_days = (diff_ms / 86_400_000.0).floor() as i64;

    if diff_mins < 1 {
        "now".to_owned()
    } else if diff_mins < 60 {
        format!("{diff_mins}m")
    } else if diff_hours < 24 {
        format!("{diff_hours}h")
    } else if diff_days < 7 {
        format!("{diff_days}d")
    } else if diff_days < 30 {
        format!("{}w", diff_days / 7)
    } else if diff_days < 365 {
        format!("{}mo", diff_days / 30)
    } else {
        format!("{}y", diff_days / 365)
    }
}

#[derive(Clone)]
struct SessionTreeNode {
    session: SessionInfo,
    children: Vec<SessionTreeNode>,
    latest_activity: f64,
}

#[derive(Clone)]
struct FlatSessionNode {
    session: SessionInfo,
    depth: usize,
    is_last: bool,
    ancestor_continues: Vec<bool>,
}

fn build_session_tree(sessions: &[SessionInfo]) -> Vec<SessionTreeNode> {
    let mut by_path: HashMap<String, usize> = HashMap::new();
    let mut nodes: Vec<SessionTreeNode> = sessions
        .iter()
        .enumerate()
        .map(|(i, s)| {
            by_path.insert(session_path_key(&s.path), i);
            SessionTreeNode {
                session: s.clone(),
                children: Vec::new(),
                latest_activity: s.modified_ms,
            }
        })
        .collect();

    let mut parent_indices: Vec<Option<usize>> = vec![None; nodes.len()];
    for (i, s) in sessions.iter().enumerate() {
        if let Some(parent_path) = s.parent_session_path.as_deref() {
            let parent_key = session_path_key(parent_path);
            if let Some(&parent_idx) = by_path.get(&parent_key)
                && parent_idx != i
            {
                parent_indices[i] = Some(parent_idx);
            }
        }
    }

    // Build tree bottom-up using index map safely (acyclic guard via visited)
    let mut children_map: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut root_indices = Vec::new();
    for (idx, parent_idx) in parent_indices.iter().enumerate() {
        if let Some(p) = parent_idx {
            children_map.entry(*p).or_default().push(idx);
        } else {
            root_indices.push(idx);
        }
    }

    fn materialize(
        idx: usize,
        nodes: &[SessionTreeNode],
        children_map: &HashMap<usize, Vec<usize>>,
        depth: usize,
    ) -> SessionTreeNode {
        let mut node = nodes[idx].clone();
        if depth < 512
            && let Some(child_ids) = children_map.get(&idx)
        {
            node.children = child_ids
                .iter()
                .map(|&c| materialize(c, nodes, children_map, depth + 1))
                .collect();
        }
        let mut latest = node.session.modified_ms;
        for child in &node.children {
            if child.latest_activity > latest {
                latest = child.latest_activity;
            }
        }
        node.latest_activity = latest;
        node.children.sort_by(|a, b| {
            b.latest_activity
                .partial_cmp(&a.latest_activity)
                .unwrap_or(Ordering::Equal)
        });
        node
    }

    let mut roots: Vec<SessionTreeNode> = root_indices
        .into_iter()
        .map(|idx| materialize(idx, &nodes, &children_map, 0))
        .collect();
    roots.sort_by(|a, b| {
        b.latest_activity
            .partial_cmp(&a.latest_activity)
            .unwrap_or(Ordering::Equal)
    });
    let _ = &mut nodes;
    roots
}

fn flatten_session_tree(roots: &[SessionTreeNode]) -> Vec<FlatSessionNode> {
    fn walk(
        node: &SessionTreeNode,
        depth: usize,
        ancestor_continues: Vec<bool>,
        is_last: bool,
        out: &mut Vec<FlatSessionNode>,
    ) {
        out.push(FlatSessionNode {
            session: node.session.clone(),
            depth,
            is_last,
            ancestor_continues: ancestor_continues.clone(),
        });
        let len = node.children.len();
        for (i, child) in node.children.iter().enumerate() {
            let mut next_ancestors = ancestor_continues.clone();
            next_ancestors.push(depth > 0 && !is_last);
            walk(child, depth + 1, next_ancestors, i + 1 == len, out);
        }
    }
    let mut result = Vec::new();
    let len = roots.len();
    for (i, root) in roots.iter().enumerate() {
        walk(root, 0, Vec::new(), i + 1 == len, &mut result);
    }
    result
}

/// Outcome of deleting a session file via `trash` CLI or permanent removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteSessionOutcome {
    pub ok: bool,
    pub method: &'static str,
    pub error: Option<String>,
}

/// Deletes a session file, preferring the `trash` command when available before falling back to `remove_file`.
#[must_use]
pub fn delete_session_file(session_path: &str) -> DeleteSessionOutcome {
    let mut cmd = Command::new("trash");
    if session_path.starts_with('-') {
        cmd.arg("--");
    }
    cmd.arg(session_path);

    let trash_result = cmd.output();
    if matches!(&trash_result, Ok(out) if out.status.success()) || !Path::new(session_path).exists()
    {
        return DeleteSessionOutcome {
            ok: true,
            method: "trash",
            error: None,
        };
    }

    match std::fs::remove_file(session_path) {
        Ok(()) => DeleteSessionOutcome {
            ok: true,
            method: "unlink",
            error: None,
        },
        Err(err) => {
            let trash_hint = match trash_result {
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let first = stderr.lines().next().unwrap_or("").trim();
                    (!first.is_empty())
                        .then(|| format!("trash: {}", &first[..first.len().min(200)]))
                }
                Err(e) => Some(format!("trash: {e}")),
            };
            let error = match trash_hint {
                Some(hint) => format!("{err} ({hint})"),
                None => err.to_string(),
            };
            DeleteSessionOutcome {
                ok: false,
                method: "unlink",
                error: Some(error),
            }
        }
    }
}

struct SessionSelectorHeader {
    scope: SessionScope,
    sort_mode: SortMode,
    name_filter: NameFilter,
    loading: bool,
    load_progress: Option<(usize, usize)>,
    show_path: bool,
    confirming_delete_path: Option<String>,
    status_message: Option<StatusMessage>,
    show_rename_hint: bool,
}

impl SessionSelectorHeader {
    fn new(
        scope: SessionScope,
        sort_mode: SortMode,
        name_filter: NameFilter,
        show_rename_hint: bool,
    ) -> Self {
        Self {
            scope,
            sort_mode,
            name_filter,
            loading: false,
            load_progress: None,
            show_path: false,
            confirming_delete_path: None,
            status_message: None,
            show_rename_hint,
        }
    }
}

impl Component for SessionSelectorHeader {
    fn render(&self, width: usize) -> Vec<String> {
        let theme = current_theme();
        let title = match self.scope {
            SessionScope::Current => "Resume Session (Current Folder)",
            SessionScope::All => "Resume Session (All)",
        };
        let left_text = theme.bold(title);

        let sort_label = match self.sort_mode {
            SortMode::Threaded => "Threaded",
            SortMode::Recent => "Recent",
            SortMode::Relevance => "Fuzzy",
        };
        let sort_text = format!(
            "{}{}",
            theme.fg("muted", "Sort: "),
            theme.fg("accent", sort_label)
        );
        let name_label = match self.name_filter {
            NameFilter::All => "All",
            NameFilter::Named => "Named",
        };
        let name_text = format!(
            "{}{}",
            theme.fg("muted", "Name: "),
            theme.fg("accent", name_label)
        );

        let scope_text = if self.loading {
            let progress = self
                .load_progress
                .map(|(loaded, total)| format!("{loaded}/{total}"))
                .unwrap_or_else(|| "...".to_owned());
            format!(
                "{}{}",
                theme.fg("muted", "○ Current Folder | "),
                theme.fg("accent", &format!("Loading {progress}"))
            )
        } else {
            match self.scope {
                SessionScope::Current => format!(
                    "{}{}",
                    theme.fg("accent", "◉ Current Folder"),
                    theme.fg("muted", " | ○ All")
                ),
                SessionScope::All => format!(
                    "{}{}",
                    theme.fg("muted", "○ Current Folder | "),
                    theme.fg("accent", "◉ All")
                ),
            }
        };

        let right_text = truncate_to_width(
            &format!("{scope_text}  {name_text}  {sort_text}"),
            width,
            "",
            false,
        );
        let available_left = width.saturating_sub(visible_width(&right_text) + 1);
        let left = truncate_to_width(&left_text, available_left, "", false);
        let spacing = width.saturating_sub(visible_width(&left) + visible_width(&right_text));

        let (hint_line1, hint_line2) = if self.confirming_delete_path.is_some() {
            let confirm_hint = format!(
                "Delete session? {} · {}",
                key_hint_active("tui.select.confirm", "confirm"),
                key_hint_active("tui.select.cancel", "cancel")
            );
            (
                theme.fg(
                    "error",
                    &truncate_to_width(&confirm_hint, width, "…", false),
                ),
                String::new(),
            )
        } else if let Some(msg) = &self.status_message {
            let color = match msg.tone {
                StatusTone::Error => "error",
                StatusTone::Info => "accent",
            };
            (
                theme.fg(color, &truncate_to_width(&msg.message, width, "…", false)),
                String::new(),
            )
        } else {
            let path_state = if self.show_path { "(on)" } else { "(off)" };
            let sep = theme.fg("muted", " · ");
            let h1 = format!(
                "{}{sep}{}",
                key_hint_active("tui.input.tab", "scope"),
                theme.fg("muted", r#"re:<pattern> regex · "phrase" exact"#)
            );
            let mut h2_parts = vec![
                key_hint_active("app.session.toggleSort", "sort"),
                key_hint_active("app.session.toggleNamedFilter", "named"),
                key_hint_active("app.session.delete", "delete"),
                key_hint_active("app.session.togglePath", &format!("path {path_state}")),
            ];
            if self.show_rename_hint {
                h2_parts.push(key_hint_active("app.session.rename", "rename"));
            }
            (
                truncate_to_width(&h1, width, "…", false),
                truncate_to_width(&h2_parts.join(&sep), width, "…", false),
            )
        };

        vec![
            format!("{left}{}{right_text}", " ".repeat(spacing)),
            hint_line1,
            hint_line2,
        ]
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Interactive searchable session list inside [`SessionSelectorComponent`].
pub struct SessionList {
    all_sessions: Vec<SessionInfo>,
    filtered_sessions: Vec<FlatSessionNode>,
    selected_index: usize,
    selection_touched: bool,
    pending_selected_path: Option<String>,
    search_input: Input,
    focused: bool,
    show_cwd: bool,
    sort_mode: SortMode,
    name_filter: NameFilter,
    keybindings: Rc<KeybindingsManager>,
    show_path: bool,
    confirming_delete_path: Option<String>,
    current_session_path_key: Option<String>,
    max_visible: usize,
}

impl SessionList {
    /// Creates a session list for `sessions`.
    #[must_use]
    pub fn new(
        sessions: Vec<SessionInfo>,
        show_cwd: bool,
        sort_mode: SortMode,
        name_filter: NameFilter,
        keybindings: Rc<KeybindingsManager>,
        current_session_file_path: Option<&str>,
    ) -> Self {
        let mut list = Self {
            all_sessions: sessions,
            filtered_sessions: Vec::new(),
            selected_index: 0,
            selection_touched: false,
            pending_selected_path: None,
            search_input: Input::new(InputOptions::default()),
            focused: false,
            show_cwd,
            sort_mode,
            name_filter,
            keybindings,
            show_path: false,
            confirming_delete_path: None,
            current_session_path_key: current_session_file_path.map(session_path_key),
            max_visible: MAX_VISIBLE,
        };
        list.filter_sessions("");
        list
    }

    /// Returns the file path of the currently highlighted session.
    #[must_use]
    pub fn selected_session_path(&self) -> Option<&str> {
        self.filtered_sessions
            .get(self.selected_index)
            .map(|n| n.session.path.as_str())
    }

    /// Updates sort order and refreshes filtered rows.
    pub fn set_sort_mode(&mut self, mode: SortMode) {
        self.sort_mode = mode;
        let q = self.search_input.value().to_owned();
        self.filter_sessions(&q);
    }

    /// Updates named-session filter and refreshes filtered rows.
    pub fn set_name_filter(&mut self, filter: NameFilter) {
        self.name_filter = filter;
        let q = self.search_input.value().to_owned();
        self.filter_sessions(&q);
    }

    /// Replaces loaded session items while keeping selection identity if possible.
    pub fn set_sessions(&mut self, sessions: Vec<SessionInfo>, show_cwd: bool, partial: bool) {
        let pending = self
            .selection_touched
            .then(|| self.pending_selected_path.clone())
            .flatten();
        let selected_path = if self.selection_touched {
            pending.or_else(|| self.selected_session_path().map(str::to_owned))
        } else {
            None
        };
        self.all_sessions = sessions;
        self.show_cwd = show_cwd;
        let q = self.search_input.value().to_owned();
        self.filter_sessions(&q);

        if !self.selection_touched {
            self.selected_index = 0;
        } else if let Some(target) = selected_path {
            if let Some(idx) = self
                .filtered_sessions
                .iter()
                .position(|n| n.session.path == target)
            {
                self.selected_index = idx;
                self.pending_selected_path = None;
            } else if partial {
                self.pending_selected_path = Some(target);
            } else {
                self.pending_selected_path = None;
            }
        }
    }

    fn filter_sessions(&mut self, query: &str) {
        let trimmed = query.trim();
        let name_filtered: Vec<SessionInfo> = match self.name_filter {
            NameFilter::All => self.all_sessions.clone(),
            NameFilter::Named => self
                .all_sessions
                .iter()
                .filter(|s| has_session_name(s))
                .cloned()
                .collect(),
        };

        if self.sort_mode == SortMode::Threaded && trimmed.is_empty() {
            let roots = build_session_tree(&name_filtered);
            self.filtered_sessions = flatten_session_tree(&roots);
        } else {
            let flat =
                filter_and_sort_sessions(&name_filtered, query, self.sort_mode, NameFilter::All);
            self.filtered_sessions = flat
                .into_iter()
                .map(|session| FlatSessionNode {
                    session,
                    depth: 0,
                    is_last: true,
                    ancestor_continues: Vec::new(),
                })
                .collect();
        }
        self.selected_index = if self.filtered_sessions.is_empty() {
            0
        } else {
            self.selected_index.min(self.filtered_sessions.len() - 1)
        };
    }

    fn is_current_session_path(&self, path: &str) -> bool {
        self.current_session_path_key
            .as_ref()
            .is_some_and(|key| session_path_key(path) == *key)
    }

    fn build_tree_prefix(&self, node: &FlatSessionNode) -> String {
        if node.depth == 0 {
            return String::new();
        }
        let mut prefix: String = node
            .ancestor_continues
            .iter()
            .map(|continues| if *continues { "│  " } else { "   " })
            .collect();
        prefix.push_str(if node.is_last { "└─ " } else { "├─ " });
        prefix
    }
}

impl Component for SessionList {
    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.search_input.set_focused(focused);
    }

    fn render(&self, width: usize) -> Vec<String> {
        let theme = current_theme();
        let mut lines = self.search_input.render(width);
        lines.push(String::new());

        if self.filtered_sessions.is_empty() {
            let empty_msg = if self.name_filter == NameFilter::Named {
                let toggle_key = key_text("app.session.toggleNamedFilter");
                if self.show_cwd {
                    format!("  No named sessions found. Press {toggle_key} to show all.")
                } else {
                    format!(
                        "  No named sessions in current folder. Press {toggle_key} to show all, or {} to view all.",
                        key_text("tui.input.tab")
                    )
                }
            } else if self.show_cwd {
                "  No sessions found".to_owned()
            } else {
                format!(
                    "  No sessions in current folder. Press {} to view all.",
                    key_text("tui.input.tab")
                )
            };
            lines.push(theme.fg("muted", &truncate_to_width(&empty_msg, width, "…", false)));
            return lines;
        }

        let len = self.filtered_sessions.len();
        let start_index = len
            .saturating_sub(self.max_visible)
            .min(self.selected_index.saturating_sub(self.max_visible / 2));
        let end_index = (start_index + self.max_visible).min(len);
        let now = now_ms();
        let home = home_dir();
        let platform = current_platform();

        for (i, node) in self
            .filtered_sessions
            .iter()
            .enumerate()
            .take(end_index)
            .skip(start_index)
        {
            let session = &node.session;
            let is_selected = i == self.selected_index;
            let is_confirming_delete = self
                .confirming_delete_path
                .as_deref()
                .is_some_and(|p| p == session.path);
            let is_current = self.is_current_session_path(&session.path);

            let prefix = self.build_tree_prefix(node);
            let has_name = session.name.is_some();
            let raw_display = session.name.as_deref().unwrap_or(&session.first_message);
            let normalized_msg: String = raw_display
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect::<String>()
                .trim()
                .to_owned();

            let age = format_session_date(session.modified_ms, now);
            let mut right_part = format!("{} {age}", session.message_count);
            if self.show_cwd && !session.cwd.is_empty() {
                right_part = format!(
                    "{} {right_part}",
                    shorten_home_path(&session.cwd, &home, platform)
                );
            }
            if self.show_path {
                right_part = format!(
                    "{} {right_part}",
                    shorten_home_path(&session.path, &home, platform)
                );
            }

            let cursor = if is_selected {
                theme.fg("accent", "› ")
            } else {
                "  ".to_owned()
            };
            let prefix_width = visible_width(&prefix);
            let right_width = visible_width(&right_part) + 2;
            let available_msg = width.saturating_sub(2 + prefix_width + right_width).max(10);
            let truncated_msg = truncate_to_width(&normalized_msg, available_msg, "…", false);

            let mut styled_msg = if is_confirming_delete {
                theme.fg("error", &truncated_msg)
            } else if is_current {
                theme.fg("accent", &truncated_msg)
            } else if has_name {
                theme.fg("warning", &truncated_msg)
            } else {
                truncated_msg
            };
            if is_selected {
                styled_msg = theme.bold(&styled_msg);
            }

            let left_part = format!("{cursor}{}{styled_msg}", theme.fg("dim", &prefix));
            let left_width = visible_width(&left_part);
            let spacing = width
                .saturating_sub(left_width + visible_width(&right_part))
                .max(1);
            let styled_right = theme.fg(
                if is_confirming_delete { "error" } else { "dim" },
                &right_part,
            );
            let mut line = format!("{left_part}{}{styled_right}", " ".repeat(spacing));
            if is_selected {
                line = theme.bg("selectedBg", &line);
            }
            lines.push(truncate_to_width(&line, width, "...", false));
        }

        if start_index > 0 || end_index < len {
            let scroll_text = format!("  ({}/{len})", self.selected_index + 1);
            lines.push(theme.fg("muted", &truncate_to_width(&scroll_text, width, "", false)));
        }

        lines
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Callback persisting a renamed session title.
pub type RenameSessionCallback = Rc<dyn Fn(&str, Option<&str>) -> Result<(), String>>;

/// Optional configuration for [`SessionSelectorComponent`].
#[derive(Clone, Default)]
pub struct SessionSelectorOptions {
    /// Callback persisting a renamed session title.
    pub rename_session: Option<RenameSessionCallback>,
    /// Show rename hint even when no rename handler is installed.
    pub show_rename_hint: Option<bool>,
    /// Keybindings override (defaults to active global keybindings).
    pub keybindings: Option<Rc<KeybindingsManager>>,
}

/// Callbacks triggered by [`SessionSelectorComponent`].
pub struct SessionSelectorCallbacks {
    pub on_select: Box<dyn FnMut(&str)>,
    pub on_cancel: Box<dyn FnMut()>,
    pub on_exit: Box<dyn FnMut()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectorMode {
    List,
    Rename,
}

/// Full-featured bordered session picker supporting scope switching, tree sorting, search, rename, and deletion.
pub struct SessionSelectorComponent {
    header: Rc<RefCell<SessionSelectorHeader>>,
    list: Rc<RefCell<SessionList>>,
    scope: SessionScope,
    sort_mode: SortMode,
    name_filter: NameFilter,
    current_sessions: Option<Vec<SessionInfo>>,
    all_sessions: Option<Vec<SessionInfo>>,
    mode: SelectorMode,
    rename_input: Rc<RefCell<Input>>,
    rename_target_path: Option<String>,
    rename_session: Option<RenameSessionCallback>,
    ui: Option<Rc<dyn ThemeTuiHost>>,
    callbacks: SessionSelectorCallbacks,
    focused: bool,
    container: Container,
}

impl SessionSelectorComponent {
    /// Creates a new session selector initialized with `current_sessions`.
    #[must_use]
    pub fn new(
        current_sessions: Vec<SessionInfo>,
        all_sessions: Option<Vec<SessionInfo>>,
        callbacks: SessionSelectorCallbacks,
        ui: Option<Rc<dyn ThemeTuiHost>>,
        options: SessionSelectorOptions,
        current_session_file_path: Option<&str>,
    ) -> Self {
        let keybindings = options.keybindings.unwrap_or_else(get_keybindings);
        let show_rename_hint = options
            .show_rename_hint
            .unwrap_or(options.rename_session.is_some());
        let header = Rc::new(RefCell::new(SessionSelectorHeader::new(
            SessionScope::Current,
            SortMode::Threaded,
            NameFilter::All,
            show_rename_hint,
        )));
        let list = Rc::new(RefCell::new(SessionList::new(
            current_sessions.clone(),
            false,
            SortMode::Threaded,
            NameFilter::All,
            keybindings,
            current_session_file_path,
        )));
        let mut selector = Self {
            header,
            list,
            scope: SessionScope::Current,
            sort_mode: SortMode::Threaded,
            name_filter: NameFilter::All,
            current_sessions: Some(current_sessions),
            all_sessions,
            mode: SelectorMode::List,
            rename_input: Rc::new(RefCell::new(Input::new(InputOptions::default()))),
            rename_target_path: None,
            rename_session: options.rename_session,
            ui,
            callbacks,
            focused: false,
            container: Container::new(),
        };
        selector.rebuild_layout(true);
        selector
    }

    /// Replaces the session list for `scope` (e.g. from async background loading or progress updates).
    pub fn set_scope_sessions(
        &mut self,
        scope: SessionScope,
        sessions: Vec<SessionInfo>,
        partial: bool,
    ) {
        match scope {
            SessionScope::Current => self.current_sessions = Some(sessions.clone()),
            SessionScope::All => self.all_sessions = Some(sessions.clone()),
        }
        if self.scope == scope {
            self.header.borrow_mut().loading = partial;
            self.list
                .borrow_mut()
                .set_sessions(sessions, scope == SessionScope::All, partial);
            if let Some(ui) = &self.ui {
                ui.request_render(false);
            }
        }
    }

    /// Reports progressive load counters for `scope`.
    pub fn set_loading_progress(&mut self, scope: SessionScope, loaded: usize, total: usize) {
        if self.scope == scope {
            let mut header = self.header.borrow_mut();
            header.loading = true;
            header.load_progress = Some((loaded, total));
            if let Some(ui) = &self.ui {
                ui.request_render(false);
            }
        }
    }

    /// Underlying [`SessionList`] handle.
    #[must_use]
    pub fn session_list(&self) -> &Rc<RefCell<SessionList>> {
        &self.list
    }

    fn rebuild_layout(&mut self, show_header: bool) {
        self.container.clear();
        self.container
            .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        self.container
            .add_child(Rc::new(RefCell::new(DynamicBorder::with_style(Rc::new(|s| {
                current_theme().fg("accent", s)
            })))) as SharedComponent);
        self.container
            .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        if show_header {
            self.container
                .add_child(Rc::clone(&self.header) as SharedComponent);
            self.container
                .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        }
        if self.mode == SelectorMode::Rename {
            let theme = current_theme();
            let mut panel = Container::new();
            panel.add_child(Rc::new(RefCell::new(Text::new(
                theme.bold("Rename Session"),
                1,
                0,
                None,
            ))) as SharedComponent);
            panel.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            panel.add_child(Rc::clone(&self.rename_input) as SharedComponent);
            panel.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            panel.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg(
                    "muted",
                    &format!(
                        "{} to save · {} to cancel",
                        key_text("tui.input.submit"),
                        key_text("tui.select.cancel")
                    ),
                ),
                1,
                0,
                None,
            ))) as SharedComponent);
            self.container
                .add_child(Rc::new(RefCell::new(panel)) as SharedComponent);
        } else {
            self.container
                .add_child(Rc::clone(&self.list) as SharedComponent);
        }
        self.container
            .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        self.container
            .add_child(Rc::new(RefCell::new(DynamicBorder::with_style(Rc::new(|s| {
                current_theme().fg("accent", s)
            })))) as SharedComponent);
    }

    fn toggle_scope(&mut self) {
        self.scope = match self.scope {
            SessionScope::Current => SessionScope::All,
            SessionScope::All => SessionScope::Current,
        };
        let sessions = match self.scope {
            SessionScope::Current => self.current_sessions.clone(),
            SessionScope::All => self.all_sessions.clone(),
        };
        let loading = sessions.is_none();
        {
            let mut header = self.header.borrow_mut();
            header.scope = self.scope;
            header.loading = loading;
        }
        self.list.borrow_mut().set_sessions(
            sessions.unwrap_or_default(),
            self.scope == SessionScope::All,
            loading,
        );
        if let Some(ui) = &self.ui {
            ui.request_render(false);
        }
    }

    fn toggle_sort_mode(&mut self) {
        self.sort_mode = match self.sort_mode {
            SortMode::Threaded => SortMode::Recent,
            SortMode::Recent => SortMode::Relevance,
            SortMode::Relevance => SortMode::Threaded,
        };
        self.header.borrow_mut().sort_mode = self.sort_mode;
        self.list.borrow_mut().set_sort_mode(self.sort_mode);
        if let Some(ui) = &self.ui {
            ui.request_render(false);
        }
    }

    fn toggle_name_filter(&mut self) {
        self.name_filter = match self.name_filter {
            NameFilter::All => NameFilter::Named,
            NameFilter::Named => NameFilter::All,
        };
        self.header.borrow_mut().name_filter = self.name_filter;
        self.list.borrow_mut().set_name_filter(self.name_filter);
        if let Some(ui) = &self.ui {
            ui.request_render(false);
        }
    }

    fn enter_rename_mode(&mut self, session_path: &str) {
        let current_name = self
            .current_sessions
            .iter()
            .flatten()
            .chain(self.all_sessions.iter().flatten())
            .find(|s| s.path == session_path)
            .and_then(|s| s.name.clone())
            .unwrap_or_default();
        self.mode = SelectorMode::Rename;
        self.rename_target_path = Some(session_path.to_owned());
        {
            let mut input = self.rename_input.borrow_mut();
            input.set_value(&current_name);
            input.set_focused(true);
        }
        self.rebuild_layout(false);
        if let Some(ui) = &self.ui {
            ui.request_render(false);
        }
    }

    fn exit_rename_mode(&mut self) {
        self.mode = SelectorMode::List;
        self.rename_target_path = None;
        self.rebuild_layout(true);
        if let Some(ui) = &self.ui {
            ui.request_render(false);
        }
    }

    fn confirm_rename(&mut self) {
        let next = self.rename_input.borrow().value().trim().to_owned();
        if next.is_empty() {
            return;
        }
        let Some(target) = self.rename_target_path.clone() else {
            self.exit_rename_mode();
            return;
        };
        if let Some(cb) = &self.rename_session
            && cb(&target, Some(&next)).is_ok()
        {
            for s in self
                .current_sessions
                .iter_mut()
                .flatten()
                .chain(self.all_sessions.iter_mut().flatten())
            {
                if s.path == target {
                    s.name = Some(next.clone());
                }
            }
            let active = match self.scope {
                SessionScope::Current => self.current_sessions.clone().unwrap_or_default(),
                SessionScope::All => self.all_sessions.clone().unwrap_or_default(),
            };
            self.list
                .borrow_mut()
                .set_sessions(active, self.scope == SessionScope::All, false);
        }
        self.exit_rename_mode();
    }
}

impl Component for SessionSelectorComponent {
    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.list.borrow_mut().set_focused(focused);
        self.rename_input.borrow_mut().set_focused(focused);
    }

    fn captures_viewport_input(&self) -> bool {
        self.mode != SelectorMode::Rename
    }

    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if self.mode == SelectorMode::Rename {
            if kb.matches(data, "tui.select.cancel") {
                self.exit_rename_mode();
                return;
            }
            if kb.matches(data, "tui.input.submit") || kb.matches(data, "tui.select.confirm") {
                self.confirm_rename();
                return;
            }
            self.rename_input.borrow_mut().handle_input(data);
            return;
        }

        let confirming = self.list.borrow().confirming_delete_path.clone();
        if let Some(target_path) = confirming {
            if kb.matches(data, "tui.select.confirm") {
                self.list.borrow_mut().confirming_delete_path = None;
                self.header.borrow_mut().confirming_delete_path = None;
                let outcome = delete_session_file(&target_path);
                if outcome.ok {
                    if let Some(curr) = &mut self.current_sessions {
                        curr.retain(|s| s.path != target_path);
                    }
                    if let Some(all) = &mut self.all_sessions {
                        all.retain(|s| s.path != target_path);
                    }
                    let sessions = match self.scope {
                        SessionScope::Current => self.current_sessions.clone().unwrap_or_default(),
                        SessionScope::All => self.all_sessions.clone().unwrap_or_default(),
                    };
                    self.list.borrow_mut().set_sessions(
                        sessions,
                        self.scope == SessionScope::All,
                        false,
                    );
                    let msg = if outcome.method == "trash" {
                        "Session moved to trash"
                    } else {
                        "Session deleted"
                    };
                    self.header.borrow_mut().status_message = Some(StatusMessage {
                        tone: StatusTone::Info,
                        message: msg.to_owned(),
                    });
                } else {
                    self.header.borrow_mut().status_message = Some(StatusMessage {
                        tone: StatusTone::Error,
                        message: format!(
                            "Failed to delete: {}",
                            outcome.error.as_deref().unwrap_or("Unknown error")
                        ),
                    });
                }
                if let Some(ui) = &self.ui {
                    ui.request_render(false);
                }
            } else if kb.matches(data, "tui.select.cancel") {
                self.list.borrow_mut().confirming_delete_path = None;
                self.header.borrow_mut().confirming_delete_path = None;
            }
            return;
        }

        if kb.matches(data, "tui.input.tab") {
            self.toggle_scope();
            return;
        }
        if kb.matches(data, "app.session.toggleSort") {
            self.toggle_sort_mode();
            return;
        }
        let toggle_named = self
            .list
            .borrow()
            .keybindings
            .matches(data, "app.session.toggleNamedFilter");
        if toggle_named {
            self.toggle_name_filter();
            return;
        }
        if kb.matches(data, "app.session.togglePath") {
            let show = {
                let mut list = self.list.borrow_mut();
                list.show_path = !list.show_path;
                list.show_path
            };
            self.header.borrow_mut().show_path = show;
            if let Some(ui) = &self.ui {
                ui.request_render(false);
            }
            return;
        }
        if kb.matches(data, "app.session.delete") {
            let selected = self
                .list
                .borrow()
                .selected_session_path()
                .map(str::to_owned);
            if let Some(path) = selected {
                if self.list.borrow().is_current_session_path(&path) {
                    self.header.borrow_mut().status_message = Some(StatusMessage {
                        tone: StatusTone::Error,
                        message: "Cannot delete the currently active session".to_owned(),
                    });
                } else {
                    self.list.borrow_mut().confirming_delete_path = Some(path.clone());
                    self.header.borrow_mut().confirming_delete_path = Some(path);
                }
            }
            return;
        }
        if kb.matches(data, "app.session.rename") && self.rename_session.is_some() {
            let selected = self
                .list
                .borrow()
                .selected_session_path()
                .map(str::to_owned);
            if let Some(path) = selected {
                self.enter_rename_mode(&path);
            }
            return;
        }
        if kb.matches(data, "app.session.deleteNoninvasive") {
            let empty = self.list.borrow().search_input.value().is_empty();
            if empty {
                let selected = self
                    .list
                    .borrow()
                    .selected_session_path()
                    .map(str::to_owned);
                if let Some(path) = selected
                    && !self.list.borrow().is_current_session_path(&path)
                {
                    self.list.borrow_mut().confirming_delete_path = Some(path.clone());
                    self.header.borrow_mut().confirming_delete_path = Some(path);
                }
                return;
            }
        }

        let mut list = self.list.borrow_mut();
        list.selection_touched = true;
        list.pending_selected_path = None;
        if kb.matches(data, "tui.select.up") {
            list.selected_index = list.selected_index.saturating_sub(1);
        } else if kb.matches(data, "tui.select.down") {
            if !list.filtered_sessions.is_empty() {
                list.selected_index =
                    (list.selected_index + 1).min(list.filtered_sessions.len() - 1);
            }
        } else if kb.matches(data, "tui.select.pageUp") {
            list.selected_index = list.selected_index.saturating_sub(list.max_visible);
        } else if kb.matches(data, "tui.select.pageDown") {
            if !list.filtered_sessions.is_empty() {
                list.selected_index =
                    (list.selected_index + list.max_visible).min(list.filtered_sessions.len() - 1);
            }
        } else if kb.matches(data, "tui.select.confirm") {
            if let Some(selected) = list.selected_session_path().map(str::to_owned) {
                drop(list);
                self.header.borrow_mut().status_message = None;
                (self.callbacks.on_select)(&selected);
            }
        } else if kb.matches(data, "tui.select.cancel") {
            drop(list);
            self.header.borrow_mut().status_message = None;
            (self.callbacks.on_cancel)();
        } else {
            let prev = list.search_input.value().to_owned();
            list.search_input.handle_input(data);
            let next = list.search_input.value().to_owned();
            if next != prev {
                list.filter_sessions(&next);
                if !next.trim().is_empty() {
                    list.selected_index = 0;
                    list.selection_touched = false;
                    list.pending_selected_path = None;
                }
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

    fn session(id: &str, name: Option<&str>, modified_ms: f64) -> SessionInfo {
        SessionInfo {
            path: format!("/tmp/{id}.jsonl"),
            id: id.to_owned(),
            cwd: "/workspace".to_owned(),
            name: name.map(str::to_owned),
            parent_session_path: None,
            created: "2026-01-01T00:00:00Z".to_owned(),
            modified_ms,
            message_count: 3,
            first_message: format!("hello from {id}"),
            all_messages_text: format!("hello from {id}"),
        }
    }

    #[test]
    fn builds_threaded_hierarchy_and_selects_session() {
        let mut child = session("child", Some("branch work"), 2000.0);
        child.parent_session_path = Some("/tmp/root.jsonl".to_owned());
        let root = session("root", Some("main"), 1000.0);

        let selected = Rc::new(RefCell::new(String::new()));
        let selected_ref = Rc::clone(&selected);
        let mut selector = SessionSelectorComponent::new(
            vec![root, child],
            None,
            SessionSelectorCallbacks {
                on_select: Box::new(move |path| *selected_ref.borrow_mut() = path.to_owned()),
                on_cancel: Box::new(|| {}),
                on_exit: Box::new(|| {}),
            },
            None,
            SessionSelectorOptions::default(),
            Some("/tmp/root.jsonl"),
        );

        let rendered = selector.render(100).join("\n");
        assert!(rendered.contains("Resume Session"));
        assert!(rendered.contains("main"));
        assert!(rendered.contains("branch work"));

        selector.handle_input("\r");
        assert_eq!(*selected.borrow(), "/tmp/root.jsonl");
    }

    #[test]
    fn formats_relative_session_dates() {
        let base = 1_000_000_000.0;
        assert_eq!(format_session_date(base - 10_000.0, base), "now");
        assert_eq!(format_session_date(base - 120_000.0, base), "2m");
        assert_eq!(format_session_date(base - 7_200_000.0, base), "2h");
    }
}
