// Interactive session tree browser/navigator component, ported from
// `modes/interactive/components/tree-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use dpi_ai_core::JsonValue;
use dpi_tui::component::{CURSOR_MARKER, Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::components::input::{Input, InputOptions};
use dpi_tui::keybindings::get_keybindings;
use dpi_tui::transform::{slice_by_column, truncate_to_width, wrap_text_with_ansi};
use dpi_tui::width::visible_width;

use crate::core::tools::render_utils::format_read_line_range;
use crate::modes::interactive::components::keybinding_hints::{
    KeyTextFormatOptions, format_key_text, key_hint_active,
};
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::current_theme;
use crate::session_manager::{SessionEntry, SessionTreeNode};
use crate::utils::paths::{PathPlatform, shorten_home_path};

const TREE_GUTTER_WIDTH: usize = 2;
const MIN_VISIBLE_ANCHOR_CONTENT_WIDTH: usize = 4;
const MAX_VISIBLE_ANCHOR_CONTENT_WIDTH: usize = 20;
const MIN_ANCHOR_CONTEXT_WIDTH: usize = 2;
const MAX_ANCHOR_CONTEXT_WIDTH: usize = 12;

/// Entry visibility filter mode for the tree browser.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilterMode {
    #[default]
    Default,
    NoTools,
    UserOnly,
    LabeledOnly,
    All,
}

impl FilterMode {
    /// Parses a serialized `treeFilterMode` setting string.
    #[must_use]
    pub fn from_setting(value: &str) -> Self {
        match value {
            "no-tools" => Self::NoTools,
            "user-only" => Self::UserOnly,
            "labeled-only" => Self::LabeledOnly,
            "all" => Self::All,
            _ => Self::Default,
        }
    }
}

#[derive(Clone, Copy)]
struct GutterInfo {
    position: usize,
    show: bool,
}

#[derive(Clone)]
struct FlatNode {
    node: SessionTreeNode,
    indent: usize,
    show_connector: bool,
    is_last: bool,
    gutters: Vec<GutterInfo>,
    is_virtual_root_child: bool,
}

struct HorizontalViewportRow {
    gutter: String,
    body: String,
    anchor_col: usize,
    body_width: usize,
    is_selected: bool,
}

#[derive(Clone)]
struct ToolCallInfo {
    name: String,
    arguments: JsonValue,
}

fn entry_id(entry: &SessionEntry) -> &str {
    match entry {
        SessionEntry::Message { id, .. }
        | SessionEntry::ThinkingLevelChange { id, .. }
        | SessionEntry::ModelChange { id, .. }
        | SessionEntry::Usage { id, .. }
        | SessionEntry::Compaction { id, .. }
        | SessionEntry::BranchSummary { id, .. }
        | SessionEntry::Custom { id, .. }
        | SessionEntry::CustomMessage { id, .. }
        | SessionEntry::ContextEdit { id, .. }
        | SessionEntry::Label { id, .. }
        | SessionEntry::SessionInfo { id, .. }
        | SessionEntry::Unknown { id, .. } => id,
    }
}

fn entry_parent_id(entry: &SessionEntry) -> Option<&str> {
    match entry {
        SessionEntry::Message { parent_id, .. }
        | SessionEntry::ThinkingLevelChange { parent_id, .. }
        | SessionEntry::ModelChange { parent_id, .. }
        | SessionEntry::Usage { parent_id, .. }
        | SessionEntry::Compaction { parent_id, .. }
        | SessionEntry::BranchSummary { parent_id, .. }
        | SessionEntry::Custom { parent_id, .. }
        | SessionEntry::CustomMessage { parent_id, .. }
        | SessionEntry::ContextEdit { parent_id, .. }
        | SessionEntry::Label { parent_id, .. }
        | SessionEntry::SessionInfo { parent_id, .. }
        | SessionEntry::Unknown { parent_id, .. } => parent_id.as_deref(),
    }
}

fn render_horizontal_viewport(rows: &[HorizontalViewportRow], width: usize) -> Vec<String> {
    let viewport_width = width.saturating_sub(TREE_GUTTER_WIDTH);
    let max_body_width = rows.iter().map(|r| r.body_width).max().unwrap_or(0);
    let max_horizontal_scroll = max_body_width.saturating_sub(viewport_width);
    let selected_row = rows.iter().find(|r| r.is_selected);

    let mut horizontal_scroll = 0usize;
    if let Some(selected) = selected_row
        && max_horizontal_scroll > 0
    {
        let min_visible = (viewport_width / 3).clamp(
            MIN_VISIBLE_ANCHOR_CONTENT_WIDTH,
            MAX_VISIBLE_ANCHOR_CONTENT_WIDTH,
        );
        if selected.anchor_col > viewport_width.saturating_sub(min_visible) {
            let anchor_context =
                (viewport_width / 4).clamp(MIN_ANCHOR_CONTEXT_WIDTH, MAX_ANCHOR_CONTEXT_WIDTH);
            horizontal_scroll =
                max_horizontal_scroll.min(selected.anchor_col.saturating_sub(anchor_context));
        }
    }

    rows.iter()
        .map(|row| {
            let line = if horizontal_scroll > 0 {
                format!(
                    "{}{}\x1b[0m",
                    row.gutter,
                    slice_by_column(&row.body, horizontal_scroll, viewport_width, true)
                )
            } else {
                format!("{}{}", row.gutter, row.body)
            };
            truncate_to_width(&line, width, "", false)
        })
        .collect()
}

fn node_contains_leaf(node: &SessionTreeNode, leaf_id: Option<&str>) -> bool {
    let Some(target) = leaf_id else {
        return false;
    };
    if entry_id(&node.entry) == target {
        return true;
    }
    node.children
        .iter()
        .any(|c| node_contains_leaf(c, Some(target)))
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

fn extract_full_content(content: &JsonValue) -> String {
    match content {
        JsonValue::String(s) => s.clone(),
        JsonValue::Array(arr) => arr
            .iter()
            .filter_map(|block| {
                let obj = block.as_object()?;
                if obj.get("type").and_then(JsonValue::as_str) == Some("text") {
                    obj.get("text").and_then(JsonValue::as_str)
                } else {
                    None
                }
            })
            .collect::<String>(),
        _ => String::new(),
    }
}

fn has_text_content(content: Option<&JsonValue>) -> bool {
    match content {
        Some(JsonValue::String(s)) => !s.trim().is_empty(),
        Some(JsonValue::Array(arr)) => arr.iter().any(|block| {
            block
                .as_object()
                .filter(|obj| obj.get("type").and_then(JsonValue::as_str) == Some("text"))
                .and_then(|obj| obj.get("text").and_then(JsonValue::as_str))
                .is_some_and(|s| !s.trim().is_empty())
        }),
        _ => false,
    }
}

/// Callback invoked when copying a branch entry's text.
pub type TreeCopyCallback = Box<dyn FnMut(Option<&str>)>;
/// Callback invoked when selecting a tree entry id.
pub type TreeSelectCallback = Box<dyn FnMut(&str)>;

struct StackEntry<T> {
    item: T,
    indent: usize,
    just_branched: bool,
    show_connector: bool,
    is_last: bool,
    gutters: Vec<GutterInfo>,
    is_virtual_root_child: bool,
}

/// Flattened navigable tree list with folding, filtering, search, and copy/label actions.
pub struct TreeList {
    flat_nodes: Vec<FlatNode>,
    filtered_nodes: Vec<FlatNode>,
    selected_index: usize,
    current_leaf_id: Option<String>,
    max_visible_lines: usize,
    filter_mode: FilterMode,
    search_query: String,
    tool_call_map: HashMap<String, ToolCallInfo>,
    multiple_roots: bool,
    show_label_timestamps: bool,
    active_path_ids: HashSet<String>,
    visible_parent_map: HashMap<String, Option<String>>,
    visible_children_map: HashMap<Option<String>, Vec<String>>,
    last_selected_id: Option<String>,
    folded_nodes: HashSet<String>,
    pending_label_edit: Option<(String, Option<String>)>,
    on_select: Option<TreeSelectCallback>,
    on_cancel: Option<Box<dyn FnMut()>>,
    on_copy: Option<TreeCopyCallback>,
}

impl TreeList {
    /// Creates a navigable tree list rooted at `tree`.
    #[must_use]
    pub fn new(
        tree: &[SessionTreeNode],
        current_leaf_id: Option<&str>,
        max_visible_lines: usize,
        initial_selected_id: Option<&str>,
        initial_filter_mode: Option<FilterMode>,
    ) -> Self {
        let mut list = Self {
            flat_nodes: Vec::new(),
            filtered_nodes: Vec::new(),
            selected_index: 0,
            current_leaf_id: current_leaf_id.map(str::to_owned),
            max_visible_lines,
            filter_mode: initial_filter_mode.unwrap_or_default(),
            search_query: String::new(),
            tool_call_map: HashMap::new(),
            multiple_roots: tree.len() > 1,
            show_label_timestamps: false,
            active_path_ids: HashSet::new(),
            visible_parent_map: HashMap::new(),
            visible_children_map: HashMap::new(),
            last_selected_id: None,
            folded_nodes: HashSet::new(),
            pending_label_edit: None,
            on_select: None,
            on_cancel: None,
            on_copy: None,
        };
        list.flat_nodes = list.flatten_tree(tree);
        list.build_active_path();
        list.apply_filter();

        let target_id = initial_selected_id.or(current_leaf_id);
        list.selected_index = list.find_nearest_visible_index(target_id);
        list.last_selected_id = list
            .filtered_nodes
            .get(list.selected_index)
            .map(|n| entry_id(&n.node.entry).to_owned());
        list
    }

    /// Returns the active live search query.
    #[must_use]
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    /// Returns the currently highlighted session tree node.
    #[must_use]
    pub fn selected_node(&self) -> Option<&SessionTreeNode> {
        self.filtered_nodes
            .get(self.selected_index)
            .map(|n| &n.node)
    }

    /// Updates a node's label after inline editing.
    pub fn update_node_label(
        &mut self,
        id: &str,
        label: Option<&str>,
        label_timestamp: Option<&str>,
    ) {
        for flat in &mut self.flat_nodes {
            if entry_id(&flat.node.entry) == id {
                flat.node.label = label.map(str::to_owned);
                flat.node.label_timestamp = label.map(|_| {
                    label_timestamp
                        .map(str::to_owned)
                        .unwrap_or_else(|| "now".to_owned())
                });
                break;
            }
        }
        self.apply_filter();
    }

    fn find_nearest_visible_index(&self, target: Option<&str>) -> usize {
        if self.filtered_nodes.is_empty() {
            return 0;
        }
        let mut entry_map = HashMap::new();
        for flat in &self.flat_nodes {
            entry_map.insert(entry_id(&flat.node.entry), flat);
        }
        let mut visible_index = HashMap::new();
        for (i, flat) in self.filtered_nodes.iter().enumerate() {
            visible_index.insert(entry_id(&flat.node.entry), i);
        }
        let mut current = target;
        while let Some(id) = current {
            if let Some(&idx) = visible_index.get(id) {
                return idx;
            }
            let Some(node) = entry_map.get(id) else {
                break;
            };
            current = entry_parent_id(&node.node.entry);
        }
        self.filtered_nodes.len() - 1
    }

    fn build_active_path(&mut self) {
        self.active_path_ids.clear();
        let Some(leaf_id) = self.current_leaf_id.clone() else {
            return;
        };
        let mut parent_map = HashMap::new();
        for flat in &self.flat_nodes {
            parent_map.insert(
                entry_id(&flat.node.entry).to_owned(),
                entry_parent_id(&flat.node.entry).map(str::to_owned),
            );
        }
        let mut current = Some(leaf_id);
        while let Some(id) = current {
            self.active_path_ids.insert(id.clone());
            current = parent_map.get(&id).and_then(Clone::clone);
        }
    }

    fn flatten_tree(&mut self, roots: &[SessionTreeNode]) -> Vec<FlatNode> {
        let mut result = Vec::new();
        self.tool_call_map.clear();

        let multiple_roots = roots.len() > 1;
        let leaf = self.current_leaf_id.as_deref();
        let mut ordered_roots = roots.to_vec();
        ordered_roots.sort_by_key(|r| usize::from(!node_contains_leaf(r, leaf)));

        let mut stack: Vec<StackEntry<SessionTreeNode>> = Vec::new();
        let len = ordered_roots.len();
        for (i, root) in ordered_roots.into_iter().enumerate().rev() {
            let is_last = i + 1 == len;
            stack.push(StackEntry {
                item: root,
                indent: usize::from(multiple_roots),
                just_branched: multiple_roots,
                show_connector: multiple_roots,
                is_last,
                gutters: Vec::new(),
                is_virtual_root_child: multiple_roots,
            });
        }

        while let Some(StackEntry {
            item: node,
            indent,
            just_branched,
            show_connector,
            is_last,
            gutters,
            is_virtual_root_child,
        }) = stack.pop()
        {
            if let SessionEntry::Message { message, .. } = &node.entry
                && message.get("role").and_then(JsonValue::as_str) == Some("assistant")
                && let Some(arr) = message.get("content").and_then(JsonValue::as_array)
            {
                for block in arr {
                    if let Some(obj) = block.as_object()
                        && obj.get("type").and_then(JsonValue::as_str) == Some("toolCall")
                        && let (Some(id), Some(name)) = (
                            obj.get("id").and_then(JsonValue::as_str),
                            obj.get("name").and_then(JsonValue::as_str),
                        )
                    {
                        let arguments = obj.get("arguments").cloned().unwrap_or_else(|| {
                            JsonValue::Object(dpi_ai_core::JsonObject::default())
                        });
                        self.tool_call_map.insert(
                            id.to_owned(),
                            ToolCallInfo {
                                name: name.to_owned(),
                                arguments,
                            },
                        );
                    }
                }
            }

            let children = node.children.clone();
            let multiple_children = children.len() > 1;
            let mut prioritized = Vec::new();
            let mut rest = Vec::new();
            for child in children {
                if node_contains_leaf(&child, leaf) {
                    prioritized.push(child);
                } else {
                    rest.push(child);
                }
            }
            prioritized.extend(rest);

            let child_indent = if multiple_children || (just_branched && indent > 0) {
                indent + 1
            } else {
                indent
            };

            let connector_displayed = show_connector && !is_virtual_root_child;
            let current_display_indent = if self.multiple_roots {
                indent.saturating_sub(1)
            } else {
                indent
            };
            let connector_position = current_display_indent.saturating_sub(1);
            let mut child_gutters = gutters.clone();
            if connector_displayed {
                child_gutters.push(GutterInfo {
                    position: connector_position,
                    show: !is_last,
                });
            }

            result.push(FlatNode {
                node,
                indent,
                show_connector,
                is_last,
                gutters,
                is_virtual_root_child,
            });

            let child_len = prioritized.len();
            for (i, child) in prioritized.into_iter().enumerate().rev() {
                stack.push(StackEntry {
                    item: child,
                    indent: child_indent,
                    just_branched: multiple_children,
                    show_connector: multiple_children,
                    is_last: i + 1 == child_len,
                    gutters: child_gutters.clone(),
                    is_virtual_root_child: false,
                });
            }
        }

        result
    }

    fn apply_filter(&mut self) {
        if let Some(selected) = self.filtered_nodes.get(self.selected_index) {
            self.last_selected_id = Some(entry_id(&selected.node.entry).to_owned());
        }

        let search_tokens: Vec<String> = self
            .search_query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();

        let current_leaf = self.current_leaf_id.as_deref();
        let mode = self.filter_mode;
        self.filtered_nodes = self
            .flat_nodes
            .iter()
            .filter(|flat| {
                let entry = &flat.node.entry;
                if matches!(entry, SessionEntry::Usage { .. }) {
                    return false;
                }
                let is_current_leaf = current_leaf == Some(entry_id(entry));
                if let SessionEntry::Message { message, .. } = entry
                    && message.get("role").and_then(JsonValue::as_str) == Some("assistant")
                    && !is_current_leaf
                {
                    let has_text = has_text_content(message.get("content"));
                    let stop_reason = message
                        .get("stopReason")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("");
                    let is_err_abort =
                        !stop_reason.is_empty() && stop_reason != "stop" && stop_reason != "toolUse";
                    if !has_text && !is_err_abort {
                        return false;
                    }
                }

                let is_settings = matches!(
                    entry,
                    SessionEntry::Label { .. }
                        | SessionEntry::ContextEdit { .. }
                        | SessionEntry::Custom { .. }
                        | SessionEntry::ModelChange { .. }
                        | SessionEntry::ThinkingLevelChange { .. }
                        | SessionEntry::SessionInfo { .. }
                );
                let passes = match mode {
                    FilterMode::UserOnly => matches!(
                        entry,
                        SessionEntry::Message { message, .. }
                            if message.get("role").and_then(JsonValue::as_str) == Some("user")
                    ),
                    FilterMode::NoTools => {
                        !is_settings
                            && !matches!(
                                entry,
                                SessionEntry::Message { message, .. }
                                    if message.get("role").and_then(JsonValue::as_str) == Some("toolResult")
                            )
                    }
                    FilterMode::LabeledOnly => flat.node.label.is_some(),
                    FilterMode::All => true,
                    FilterMode::Default => !is_settings,
                };
                if !passes {
                    return false;
                }
                if !search_tokens.is_empty() {
                    let haystack = searchable_text(&flat.node).to_lowercase();
                    return search_tokens.iter().all(|tok| haystack.contains(tok));
                }
                true
            })
            .cloned()
            .collect();

        if !self.folded_nodes.is_empty() {
            let mut skip_set = HashSet::new();
            for flat in &self.flat_nodes {
                let id = entry_id(&flat.node.entry);
                if let Some(pid) = entry_parent_id(&flat.node.entry)
                    && (self.folded_nodes.contains(pid) || skip_set.contains(pid))
                {
                    skip_set.insert(id.to_owned());
                }
            }
            self.filtered_nodes
                .retain(|flat| !skip_set.contains(entry_id(&flat.node.entry)));
        }

        self.recalculate_visual_structure();

        if let Some(last) = self.last_selected_id.clone() {
            self.selected_index = self.find_nearest_visible_index(Some(&last));
        } else if self.filtered_nodes.is_empty() {
            self.selected_index = 0;
        } else if self.selected_index >= self.filtered_nodes.len() {
            self.selected_index = self.filtered_nodes.len() - 1;
        }

        if let Some(selected) = self.filtered_nodes.get(self.selected_index) {
            self.last_selected_id = Some(entry_id(&selected.node.entry).to_owned());
        }
    }

    fn recalculate_visual_structure(&mut self) {
        if self.filtered_nodes.is_empty() {
            self.visible_parent_map.clear();
            self.visible_children_map.clear();
            return;
        }
        let visible_ids: HashSet<String> = self
            .filtered_nodes
            .iter()
            .map(|n| entry_id(&n.node.entry).to_owned())
            .collect();
        let mut parent_lookup: HashMap<String, Option<String>> = HashMap::new();
        for flat in &self.flat_nodes {
            parent_lookup.insert(
                entry_id(&flat.node.entry).to_owned(),
                entry_parent_id(&flat.node.entry).map(str::to_owned),
            );
        }

        let mut visible_parent: HashMap<String, Option<String>> = HashMap::new();
        let mut visible_children: HashMap<Option<String>, Vec<String>> = HashMap::new();
        visible_children.insert(None, Vec::new());

        for flat in &self.filtered_nodes {
            let nid = entry_id(&flat.node.entry).to_owned();
            let mut cur = parent_lookup.get(&nid).and_then(Clone::clone);
            let mut found = None;
            while let Some(pid) = cur {
                if visible_ids.contains(&pid) {
                    found = Some(pid);
                    break;
                }
                cur = parent_lookup.get(&pid).and_then(Clone::clone);
            }
            visible_parent.insert(nid.clone(), found.clone());
            visible_children.entry(found).or_default().push(nid);
        }

        let root_ids = visible_children.get(&None).cloned().unwrap_or_default();
        self.multiple_roots = root_ids.len() > 1;

        let mut index_by_id: HashMap<String, usize> = HashMap::new();
        for (i, flat) in self.filtered_nodes.iter().enumerate() {
            index_by_id.insert(entry_id(&flat.node.entry).to_owned(), i);
        }

        let mut stack: Vec<StackEntry<String>> = Vec::new();
        let rlen = root_ids.len();
        for (i, rid) in root_ids.into_iter().enumerate().rev() {
            stack.push(StackEntry {
                item: rid,
                indent: usize::from(self.multiple_roots),
                just_branched: self.multiple_roots,
                show_connector: self.multiple_roots,
                is_last: i + 1 == rlen,
                gutters: Vec::new(),
                is_virtual_root_child: self.multiple_roots,
            });
        }

        while let Some(StackEntry {
            item: node_id,
            indent,
            just_branched,
            show_connector,
            is_last,
            gutters,
            is_virtual_root_child,
        }) = stack.pop()
        {
            if let Some(&idx) = index_by_id.get(&node_id) {
                let flat = &mut self.filtered_nodes[idx];
                flat.indent = indent;
                flat.show_connector = show_connector;
                flat.is_last = is_last;
                flat.gutters = gutters.clone();
                flat.is_virtual_root_child = is_virtual_root_child;
            }
            let children = visible_children
                .get(&Some(node_id))
                .cloned()
                .unwrap_or_default();
            let multiple_children = children.len() > 1;
            let child_indent = if multiple_children || (just_branched && indent > 0) {
                indent + 1
            } else {
                indent
            };
            let connector_displayed = show_connector && !is_virtual_root_child;
            let current_display_indent = if self.multiple_roots {
                indent.saturating_sub(1)
            } else {
                indent
            };
            let connector_position = current_display_indent.saturating_sub(1);
            let mut child_gutters = gutters;
            if connector_displayed {
                child_gutters.push(GutterInfo {
                    position: connector_position,
                    show: !is_last,
                });
            }
            let clen = children.len();
            for (i, cid) in children.into_iter().enumerate().rev() {
                stack.push(StackEntry {
                    item: cid,
                    indent: child_indent,
                    just_branched: multiple_children,
                    show_connector: multiple_children,
                    is_last: i + 1 == clen,
                    gutters: child_gutters.clone(),
                    is_virtual_root_child: false,
                });
            }
        }

        self.visible_parent_map = visible_parent;
        self.visible_children_map = visible_children;
    }

    fn is_foldable(&self, entry_id: &str) -> bool {
        let Some(children) = self.visible_children_map.get(&Some(entry_id.to_owned())) else {
            return false;
        };
        if children.is_empty() {
            return false;
        }
        let parent_id = self.visible_parent_map.get(entry_id).and_then(Clone::clone);
        match parent_id {
            None => true,
            Some(pid) => self
                .visible_children_map
                .get(&Some(pid))
                .is_some_and(|sibs| sibs.len() > 1),
        }
    }

    fn find_branch_segment_start(&self, up: bool) -> usize {
        let Some(selected) = self.filtered_nodes.get(self.selected_index) else {
            return self.selected_index;
        };
        let mut current = entry_id(&selected.node.entry).to_owned();
        let index_by_id: HashMap<&str, usize> = self
            .filtered_nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (entry_id(&n.node.entry), i))
            .collect();

        if !up {
            loop {
                let children = self
                    .visible_children_map
                    .get(&Some(current.clone()))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if children.is_empty() {
                    return *index_by_id
                        .get(current.as_str())
                        .unwrap_or(&self.selected_index);
                }
                if children.len() > 1 {
                    return *index_by_id
                        .get(children[0].as_str())
                        .unwrap_or(&self.selected_index);
                }
                current = children[0].clone();
            }
        } else {
            loop {
                let parent = self.visible_parent_map.get(&current).and_then(Clone::clone);
                let Some(pid) = parent else {
                    return *index_by_id
                        .get(current.as_str())
                        .unwrap_or(&self.selected_index);
                };
                let children = self
                    .visible_children_map
                    .get(&Some(pid.clone()))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if children.len() > 1
                    && let Some(&seg) = index_by_id.get(current.as_str())
                    && seg < self.selected_index
                {
                    return seg;
                }
                current = pid;
            }
        }
    }

    fn status_labels(&self) -> String {
        let mut labels = String::new();
        match self.filter_mode {
            FilterMode::NoTools => labels.push_str(" [no-tools]"),
            FilterMode::UserOnly => labels.push_str(" [user]"),
            FilterMode::LabeledOnly => labels.push_str(" [labeled]"),
            FilterMode::All => labels.push_str(" [all]"),
            FilterMode::Default => {}
        }
        if self.show_label_timestamps {
            labels.push_str(" [+label time]");
        }
        labels
    }

    fn entry_display_text(&self, node: &SessionTreeNode, is_selected: bool) -> String {
        let theme = current_theme();
        let normalize = |s: &str| s.replace(['\n', '\t'], " ").trim().to_owned();
        let result = match &node.entry {
            SessionEntry::Message { message, .. } => {
                let role = message
                    .get("role")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("unknown");
                match role {
                    "user" => {
                        let text = message
                            .get("content")
                            .map(extract_full_content)
                            .unwrap_or_default();
                        let clipped: String = normalize(&text).chars().take(200).collect();
                        format!("{}{clipped}", theme.fg("accent", "user: "))
                    }
                    "assistant" => {
                        let raw = message
                            .get("content")
                            .map(extract_full_content)
                            .unwrap_or_default();
                        let text: String = normalize(&raw).chars().take(200).collect();
                        if !text.is_empty() {
                            format!("{}{text}", theme.fg("success", "assistant: "))
                        } else if message.get("stopReason").and_then(JsonValue::as_str)
                            == Some("aborted")
                        {
                            format!(
                                "{}{}",
                                theme.fg("success", "assistant: "),
                                theme.fg("muted", "(aborted)")
                            )
                        } else if let Some(err) =
                            message.get("errorMessage").and_then(JsonValue::as_str)
                        {
                            let clipped: String = normalize(err).chars().take(80).collect();
                            format!(
                                "{}{}",
                                theme.fg("success", "assistant: "),
                                theme.fg("error", &clipped)
                            )
                        } else {
                            format!(
                                "{}{}",
                                theme.fg("success", "assistant: "),
                                theme.fg("muted", "(no content)")
                            )
                        }
                    }
                    "toolResult" => {
                        let call_id = message.get("toolCallId").and_then(JsonValue::as_str);
                        let call = call_id.and_then(|id| self.tool_call_map.get(id));
                        if let Some(info) = call {
                            theme.fg("muted", &format_tool_call(&info.name, &info.arguments))
                        } else {
                            let name = message
                                .get("toolName")
                                .and_then(JsonValue::as_str)
                                .unwrap_or("tool");
                            theme.fg("muted", &format!("[{name}]"))
                        }
                    }
                    "bashExecution" => {
                        let cmd = message
                            .get("command")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("");
                        theme.fg("dim", &format!("[bash]: {}", normalize(cmd)))
                    }
                    other => theme.fg("dim", &format!("[{other}]")),
                }
            }
            SessionEntry::CustomMessage {
                custom_type,
                content,
                ..
            } => {
                let text = normalize(&extract_full_content(content));
                format!(
                    "{}{text}",
                    theme.fg("customMessageLabel", &format!("[{custom_type}]: "))
                )
            }
            SessionEntry::Compaction { tokens_before, .. } => {
                let k = (tokens_before / 1000.0).round() as i64;
                theme.fg("borderAccent", &format!("[compaction: {k}k tokens]"))
            }
            SessionEntry::BranchSummary { summary, .. } => {
                format!(
                    "{}{}",
                    theme.fg("warning", "[branch summary]: "),
                    normalize(summary)
                )
            }
            SessionEntry::ModelChange { model_id, .. } => {
                theme.fg("dim", &format!("[model: {model_id}]"))
            }
            SessionEntry::ThinkingLevelChange { thinking_level, .. } => {
                theme.fg("dim", &format!("[thinking: {thinking_level}]"))
            }
            SessionEntry::Custom { custom_type, .. } => {
                theme.fg("dim", &format!("[custom: {custom_type}]"))
            }
            SessionEntry::ContextEdit {
                target_id,
                replacement,
                ..
            } => {
                let verb = if replacement.is_none() {
                    "omit"
                } else {
                    "replace"
                };
                theme.fg("dim", &format!("[context {verb}: {target_id}]"))
            }
            SessionEntry::Label { label, .. } => theme.fg(
                "dim",
                &format!("[label: {}]", label.as_deref().unwrap_or("(cleared)")),
            ),
            SessionEntry::SessionInfo { name, .. } => match name.as_deref() {
                Some(n) => format!(
                    "{}{}{}",
                    theme.fg("dim", "[title: "),
                    theme.fg("dim", n),
                    theme.fg("dim", "]")
                ),
                None => format!(
                    "{}{}{}",
                    theme.fg("dim", "[title: "),
                    theme.italic(&theme.fg("dim", "empty")),
                    theme.fg("dim", "]")
                ),
            },
            _ => String::new(),
        };
        if is_selected {
            theme.bold(&result)
        } else {
            result
        }
    }
}

fn entry_copy_text(node: &SessionTreeNode) -> Option<String> {
    let text = match &node.entry {
        SessionEntry::Message { message, .. } => {
            if message.get("role").and_then(JsonValue::as_str) == Some("bashExecution") {
                message
                    .get("command")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned)
            } else if let Some(content) = message.get("content") {
                let extracted = extract_full_content(content);
                if extracted.is_empty()
                    && message.get("role").and_then(JsonValue::as_str) == Some("assistant")
                {
                    message
                        .get("errorMessage")
                        .and_then(JsonValue::as_str)
                        .map(str::to_owned)
                } else {
                    Some(extracted)
                }
            } else {
                None
            }
        }
        SessionEntry::CustomMessage { content, .. } => Some(extract_full_content(content)),
        SessionEntry::Compaction { summary, .. } | SessionEntry::BranchSummary { summary, .. } => {
            Some(summary.clone())
        }
        _ => None,
    };
    text.filter(|t| !t.trim().is_empty())
}

fn format_tool_call(name: &str, args: &JsonValue) -> String {
    let home = home_dir();
    let platform = current_platform();
    let shorten = |p: &str| shorten_home_path(p, &home, platform);
    let obj = args.as_object();
    let str_arg = |k: &str| obj.and_then(|o| o.get(k)).and_then(JsonValue::as_str);

    match name {
        "read" => {
            let path = shorten(
                str_arg("path")
                    .or_else(|| str_arg("file_path"))
                    .unwrap_or(""),
            );
            let offset = obj.and_then(|o| o.get("offset"));
            let limit = obj.and_then(|o| o.get("limit"));
            format!("[read: {path}{}]", format_read_line_range(offset, limit))
        }
        "write" => {
            let path = shorten(
                str_arg("path")
                    .or_else(|| str_arg("file_path"))
                    .unwrap_or(""),
            );
            format!("[write: {path}]")
        }
        "edit" => {
            let path = shorten(
                str_arg("path")
                    .or_else(|| str_arg("file_path"))
                    .unwrap_or(""),
            );
            format!("[edit: {path}]")
        }
        "bash" => {
            let raw = str_arg("command").unwrap_or("");
            let normalized = raw.replace(['\n', '\t'], " ");
            let cmd: String = normalized.trim().chars().take(50).collect();
            let suffix = if raw.chars().count() > 50 { "..." } else { "" };
            format!("[bash: {cmd}{suffix}]")
        }
        "grep" => {
            let pattern = str_arg("pattern").unwrap_or("");
            let path = shorten(str_arg("path").unwrap_or("."));
            format!("[grep: /{pattern}/ in {path}]")
        }
        "find" => {
            let pattern = str_arg("pattern").unwrap_or("");
            let path = shorten(str_arg("path").unwrap_or("."));
            format!("[find: {pattern} in {path}]")
        }
        "ls" => {
            let path = shorten(str_arg("path").unwrap_or("."));
            format!("[ls: {path}]")
        }
        _ => {
            let raw = args.to_json_text();
            let snippet: String = raw.chars().take(40).collect();
            let suffix = if raw.chars().count() > 40 { "..." } else { "" };
            format!("[{name}: {snippet}{suffix}]")
        }
    }
}

fn searchable_text(node: &SessionTreeNode) -> String {
    let mut parts = Vec::new();
    if let Some(label) = &node.label {
        parts.push(label.clone());
    }
    match &node.entry {
        SessionEntry::Message { message, .. } => {
            if let Some(role) = message.get("role").and_then(JsonValue::as_str) {
                parts.push(role.to_owned());
            }
            if let Some(content) = message.get("content") {
                let s: String = extract_full_content(content).chars().take(200).collect();
                parts.push(s);
            }
            if let Some(cmd) = message.get("command").and_then(JsonValue::as_str) {
                parts.push(cmd.to_owned());
            }
        }
        SessionEntry::CustomMessage {
            custom_type,
            content,
            ..
        } => {
            parts.push(custom_type.clone());
            let s: String = extract_full_content(content).chars().take(200).collect();
            parts.push(s);
        }
        SessionEntry::Compaction { .. } => parts.push("compaction".to_owned()),
        SessionEntry::BranchSummary { summary, .. } => {
            parts.push("branch summary".to_owned());
            parts.push(summary.clone());
        }
        SessionEntry::SessionInfo { name, .. } => {
            parts.push("title".to_owned());
            if let Some(n) = name {
                parts.push(n.clone());
            }
        }
        SessionEntry::ModelChange { model_id, .. } => {
            parts.push("model".to_owned());
            parts.push(model_id.clone());
        }
        SessionEntry::ThinkingLevelChange { thinking_level, .. } => {
            parts.push("thinking".to_owned());
            parts.push(thinking_level.clone());
        }
        SessionEntry::Custom { custom_type, .. } => {
            parts.push("custom".to_owned());
            parts.push(custom_type.clone());
        }
        SessionEntry::ContextEdit {
            target_id,
            replacement,
            ..
        } => {
            parts.push("context edit".to_owned());
            parts.push(
                if replacement.is_none() {
                    "omit"
                } else {
                    "replace"
                }
                .to_owned(),
            );
            parts.push(target_id.clone());
        }
        SessionEntry::Label { label, .. } => {
            parts.push("label".to_owned());
            if let Some(l) = label {
                parts.push(l.clone());
            }
        }
        _ => {}
    }
    parts.join(" ")
}

impl Component for TreeList {
    fn render(&self, width: usize) -> Vec<String> {
        let theme = current_theme();
        let mut lines = Vec::new();
        if self.filtered_nodes.is_empty() {
            lines.push(truncate_to_width(
                &theme.fg("muted", "  No entries found"),
                width,
                "",
                false,
            ));
            lines.push(truncate_to_width(
                &theme.fg("muted", &format!("  (0/0){}", self.status_labels())),
                width,
                "",
                false,
            ));
            return lines;
        }

        let len = self.filtered_nodes.len();
        let start_index = len.saturating_sub(self.max_visible_lines).min(
            self.selected_index
                .saturating_sub(self.max_visible_lines / 2),
        );
        let end_index = (start_index + self.max_visible_lines).min(len);

        let mut rows = Vec::with_capacity(end_index - start_index);
        for (i, flat) in self
            .filtered_nodes
            .iter()
            .enumerate()
            .take(end_index)
            .skip(start_index)
        {
            let eid = entry_id(&flat.node.entry);
            let is_selected = i == self.selected_index;
            let cursor = if is_selected {
                theme.fg("accent", "› ")
            } else {
                "  ".to_owned()
            };
            let display_indent = if self.multiple_roots {
                flat.indent.saturating_sub(1)
            } else {
                flat.indent
            };
            let has_connector = flat.show_connector && !flat.is_virtual_root_child;
            let connector_position = has_connector.then(|| display_indent.saturating_sub(1));
            let is_folded = self.folded_nodes.contains(eid);
            let foldable = self.is_foldable(eid);

            let mut prefix = String::new();
            for char_idx in 0..(display_indent * 3) {
                let level = char_idx / 3;
                let pos_in_level = char_idx % 3;
                if let Some(g) = flat.gutters.iter().find(|g| g.position == level) {
                    if pos_in_level == 0 {
                        prefix.push(if g.show { '│' } else { ' ' });
                    } else {
                        prefix.push(' ');
                    }
                } else if connector_position == Some(level) {
                    if pos_in_level == 0 {
                        prefix.push(if flat.is_last { '└' } else { '├' });
                    } else if pos_in_level == 1 {
                        prefix.push(if is_folded {
                            '⊞'
                        } else if foldable {
                            '⊟'
                        } else {
                            '─'
                        });
                    } else {
                        prefix.push(' ');
                    }
                } else {
                    prefix.push(' ');
                }
            }

            let fold_marker = if is_folded && !has_connector {
                theme.fg("accent", "⊞ ")
            } else {
                String::new()
            };
            let path_marker = if self.active_path_ids.contains(eid) {
                theme.fg("accent", "• ")
            } else {
                String::new()
            };
            let label = flat
                .node
                .label
                .as_deref()
                .map(|l| theme.fg("warning", &format!("[{l}] ")))
                .unwrap_or_default();
            let label_ts = if self.show_label_timestamps
                && flat.node.label.is_some()
                && let Some(ts) = flat.node.label_timestamp.as_deref()
            {
                theme.fg("muted", &format!("{ts} "))
            } else {
                String::new()
            };
            let content = self.entry_display_text(&flat.node, is_selected);
            let prefix_part = format!("{}{fold_marker}{path_marker}", theme.fg("dim", &prefix));
            let anchor_col = visible_width(&prefix_part);
            let mut gutter = cursor;
            let mut body = format!("{prefix_part}{label}{label_ts}{content}");
            if is_selected {
                gutter = theme.bg("selectedBg", &gutter);
                body = theme.bg("selectedBg", &body);
            }
            let body_width = visible_width(&body);
            rows.push(HorizontalViewportRow {
                gutter,
                body,
                anchor_col,
                body_width,
                is_selected,
            });
        }

        lines.extend(render_horizontal_viewport(&rows, width));
        lines.push(truncate_to_width(
            &theme.fg(
                "muted",
                &format!(
                    "  ({}/{}){}",
                    self.selected_index + 1,
                    self.filtered_nodes.len(),
                    self.status_labels()
                ),
            ),
            width,
            "",
            false,
        ));
        lines
    }

    fn handle_input(&mut self, key_data: &str) {
        let kb = get_keybindings();
        if kb.matches(key_data, "tui.select.up") {
            if !self.filtered_nodes.is_empty() {
                self.selected_index = if self.selected_index == 0 {
                    self.filtered_nodes.len() - 1
                } else {
                    self.selected_index - 1
                };
            }
        } else if kb.matches(key_data, "tui.select.down") {
            if !self.filtered_nodes.is_empty() {
                self.selected_index = if self.selected_index + 1 == self.filtered_nodes.len() {
                    0
                } else {
                    self.selected_index + 1
                };
            }
        } else if kb.matches(key_data, "app.tree.foldOrUp") {
            let cur_id = self
                .filtered_nodes
                .get(self.selected_index)
                .map(|n| entry_id(&n.node.entry).to_owned());
            if let Some(id) = cur_id
                && self.is_foldable(&id)
                && !self.folded_nodes.contains(&id)
            {
                self.folded_nodes.insert(id);
                self.apply_filter();
            } else {
                self.selected_index = self.find_branch_segment_start(true);
            }
        } else if kb.matches(key_data, "app.tree.unfoldOrDown") {
            let cur_id = self
                .filtered_nodes
                .get(self.selected_index)
                .map(|n| entry_id(&n.node.entry).to_owned());
            if let Some(id) = cur_id
                && self.folded_nodes.contains(&id)
            {
                self.folded_nodes.remove(&id);
                self.apply_filter();
            } else {
                self.selected_index = self.find_branch_segment_start(false);
            }
        } else if kb.matches(key_data, "tui.editor.cursorLeft")
            || kb.matches(key_data, "tui.select.pageUp")
        {
            self.selected_index = self.selected_index.saturating_sub(self.max_visible_lines);
        } else if kb.matches(key_data, "tui.editor.cursorRight")
            || kb.matches(key_data, "tui.select.pageDown")
        {
            if !self.filtered_nodes.is_empty() {
                self.selected_index = (self.selected_index + self.max_visible_lines)
                    .min(self.filtered_nodes.len() - 1);
            }
        } else if kb.matches(key_data, "tui.select.confirm") {
            if let Some(selected) = self
                .filtered_nodes
                .get(self.selected_index)
                .map(|n| entry_id(&n.node.entry).to_owned())
                && let Some(cb) = self.on_select.as_mut()
            {
                cb(&selected);
            }
        } else if kb.matches(key_data, "app.message.copy") {
            let copied = self.selected_node().and_then(entry_copy_text);
            if let Some(cb) = self.on_copy.as_mut() {
                cb(copied.as_deref());
            }
        } else if kb.matches(key_data, "tui.select.cancel") {
            if !self.search_query.is_empty() {
                self.search_query.clear();
                self.folded_nodes.clear();
                self.apply_filter();
            } else if let Some(cb) = self.on_cancel.as_mut() {
                cb();
            }
        } else if kb.matches(key_data, "app.tree.filter.default") {
            self.filter_mode = FilterMode::Default;
            self.folded_nodes.clear();
            self.apply_filter();
        } else if kb.matches(key_data, "app.tree.filter.noTools") {
            self.filter_mode = if self.filter_mode == FilterMode::NoTools {
                FilterMode::Default
            } else {
                FilterMode::NoTools
            };
            self.folded_nodes.clear();
            self.apply_filter();
        } else if kb.matches(key_data, "app.tree.filter.userOnly") {
            self.filter_mode = if self.filter_mode == FilterMode::UserOnly {
                FilterMode::Default
            } else {
                FilterMode::UserOnly
            };
            self.folded_nodes.clear();
            self.apply_filter();
        } else if kb.matches(key_data, "app.tree.filter.labeledOnly") {
            self.filter_mode = if self.filter_mode == FilterMode::LabeledOnly {
                FilterMode::Default
            } else {
                FilterMode::LabeledOnly
            };
            self.folded_nodes.clear();
            self.apply_filter();
        } else if kb.matches(key_data, "app.tree.filter.all") {
            self.filter_mode = if self.filter_mode == FilterMode::All {
                FilterMode::Default
            } else {
                FilterMode::All
            };
            self.folded_nodes.clear();
            self.apply_filter();
        } else if kb.matches(key_data, "app.tree.filter.cycleBackward") {
            self.filter_mode = match self.filter_mode {
                FilterMode::Default => FilterMode::All,
                FilterMode::NoTools => FilterMode::Default,
                FilterMode::UserOnly => FilterMode::NoTools,
                FilterMode::LabeledOnly => FilterMode::UserOnly,
                FilterMode::All => FilterMode::LabeledOnly,
            };
            self.folded_nodes.clear();
            self.apply_filter();
        } else if kb.matches(key_data, "app.tree.filter.cycleForward") {
            self.filter_mode = match self.filter_mode {
                FilterMode::Default => FilterMode::NoTools,
                FilterMode::NoTools => FilterMode::UserOnly,
                FilterMode::UserOnly => FilterMode::LabeledOnly,
                FilterMode::LabeledOnly => FilterMode::All,
                FilterMode::All => FilterMode::Default,
            };
            self.folded_nodes.clear();
            self.apply_filter();
        } else if kb.matches(key_data, "tui.editor.deleteCharBackward") {
            if !self.search_query.is_empty() {
                self.search_query.pop();
                self.folded_nodes.clear();
                self.apply_filter();
            }
        } else if kb.matches(key_data, "app.tree.editLabel") {
            if let Some(selected) = self.filtered_nodes.get(self.selected_index) {
                self.pending_label_edit = Some((
                    entry_id(&selected.node.entry).to_owned(),
                    selected.node.label.clone(),
                ));
            }
        } else if kb.matches(key_data, "app.tree.toggleLabelTimestamp") {
            self.show_label_timestamps = !self.show_label_timestamps;
        } else if !key_data.is_empty() && !key_data.chars().any(|c| c.is_control()) {
            self.search_query.push_str(key_data);
            self.folded_nodes.clear();
            self.apply_filter();
        }
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

struct SearchLine {
    focused: bool,
    tree_list: Rc<RefCell<TreeList>>,
}

impl Component for SearchLine {
    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    fn render(&self, width: usize) -> Vec<String> {
        if width == 0 {
            return vec![String::new()];
        }
        let theme = current_theme();
        let query = self.tree_list.borrow().search_query.clone();
        let line = if query.is_empty() {
            format!("  {} ", theme.fg("muted", "Type to search:"))
        } else {
            format!(
                "  {} {}",
                theme.fg("muted", "Type to search:"),
                theme.fg("accent", &query)
            )
        };
        if !self.focused {
            return vec![truncate_to_width(&line, width, "...", false)];
        }
        let content = truncate_to_width(&line, width.saturating_sub(1), "...", false);
        vec![format!("{content}{CURSOR_MARKER}\x1b[7m \x1b[27m")]
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

struct TreeHelp;

/// `compactRawKeys`: one modifier prefix for every key in the set is written once.
///
/// `["ctrl+left", "ctrl+right"]` becomes `ctrl+left/right`; keys without a shared prefix keep the
/// `+` on each (`["ctrl+o", "shift+ctrl+o"]` becomes `ctrl+o/shift+ctrl+o`), because dropping it
/// would name a key the user does not have.
fn compact_raw_keys(keys: &[String]) -> String {
    let Some(first) = keys.first() else {
        return String::new();
    };
    if keys.len() == 1 {
        return first.clone();
    }
    let parts: Vec<(&str, &str)> = keys
        .iter()
        .map(|key| match key.rfind('+') {
            Some(index) => (&key[..index + 1], &key[index + 1..]),
            None => ("", key.as_str()),
        })
        .collect();
    let prefix = parts[0].0;
    if !prefix.is_empty() && parts.iter().all(|(part_prefix, _)| *part_prefix == prefix) {
        let suffixes: Vec<&str> = parts.iter().map(|(_, suffix)| *suffix).collect();
        format!("{prefix}{}", suffixes.join("/"))
    } else {
        keys.join("/")
    }
}

fn compact_help_keys(actions: &[&str]) -> String {
    let kb = get_keybindings();
    let keys: Vec<String> = actions
        .iter()
        .filter_map(|a| {
            kb.get_keys(a)
                .into_iter()
                .next()
                .map(|k| k.as_str().to_owned())
        })
        .collect();
    if keys.is_empty() {
        return String::new();
    }
    // `compactRawKeys` first, then `formatKeyText`: a set of keys that share a modifier prefix is
    // written once (`ctrl+left/right`), which is what turns into `ctrl+←/→` rather than
    // `ctrl+←/ctrl+→`. Formatting the joined text instead loses the shared prefix, because by then
    // the string no longer holds separate keys to compare.
    let formatted = format_key_text(&compact_raw_keys(&keys), KeyTextFormatOptions::default());
    formatted
        .replace("pageUp", "pgup")
        .replace("pageDown", "pgdn")
        .replace("up", "↑")
        .replace("down", "↓")
        .replace("left", "←")
        .replace("right", "→")
}

impl Component for TreeHelp {
    fn render(&self, width: usize) -> Vec<String> {
        let theme = current_theme();
        let specs: [(&[&str], &str, bool); 8] = [
            (&["tui.select.up", "tui.select.down"], "move", false),
            (
                &["tui.editor.cursorLeft", "tui.editor.cursorRight"],
                "page",
                false,
            ),
            (
                &["app.tree.foldOrUp", "app.tree.unfoldOrDown"],
                "branch",
                false,
            ),
            (&["app.message.copy"], "copy", false),
            (&["app.tree.editLabel"], "label", false),
            (&["app.tree.toggleLabelTimestamp"], "label time", false),
            (
                &[
                    "app.tree.filter.default",
                    "app.tree.filter.noTools",
                    "app.tree.filter.userOnly",
                    "app.tree.filter.labeledOnly",
                    "app.tree.filter.all",
                ],
                "filters",
                true,
            ),
            (
                &[
                    "app.tree.filter.cycleForward",
                    "app.tree.filter.cycleBackward",
                ],
                "cycle",
                true,
            ),
        ];
        let items: Vec<String> = specs
            .iter()
            .map(|(keys, label, label_first)| {
                let text = compact_help_keys(keys);
                if text.is_empty() {
                    (*label).to_owned()
                } else if *label_first {
                    format!("{label} {text}")
                } else {
                    format!("{text} {label}")
                }
            })
            .collect();

        let available = width.max(1);
        let mut lines = Vec::new();
        let mut current_line = String::new();
        for item in items {
            let candidate = if current_line.is_empty() {
                if visible_width(&format!("  {item}")) <= available {
                    format!("  {item}")
                } else {
                    item.clone()
                }
            } else {
                format!("{current_line} · {item}")
            };
            if current_line.is_empty() || visible_width(&candidate) <= available {
                current_line = candidate;
            } else {
                lines.extend(wrap_text_with_ansi(current_line.trim_end(), available));
                current_line = if visible_width(&format!("  {item}")) <= available {
                    format!("  {item}")
                } else {
                    item
                };
            }
        }
        if !current_line.is_empty() {
            lines.extend(wrap_text_with_ansi(current_line.trim_end(), available));
        }
        lines.into_iter().map(|l| theme.fg("muted", &l)).collect()
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

struct LabelInput {
    input: Input,
    focused: bool,
    entry_id: String,
    result: Option<Option<String>>,
    cancelled: bool,
}

impl LabelInput {
    fn new(entry_id: String, current_label: Option<&str>) -> Self {
        let mut input = Input::new(InputOptions::default());
        if let Some(label) = current_label {
            input.set_value(label);
        }
        Self {
            input,
            focused: false,
            entry_id,
            result: None,
            cancelled: false,
        }
    }
}

impl Component for LabelInput {
    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.input.set_focused(focused);
    }

    fn render(&self, width: usize) -> Vec<String> {
        let theme = current_theme();
        let indent = "  ";
        let avail = width.saturating_sub(indent.len());
        let mut lines = vec![truncate_to_width(
            &format!("{indent}{}", theme.fg("muted", "Label (empty to remove):")),
            width,
            "...",
            false,
        )];
        for line in self.input.render(avail) {
            lines.push(truncate_to_width(
                &format!("{indent}{line}"),
                width,
                "...",
                false,
            ));
        }
        lines.push(truncate_to_width(
            &format!(
                "{indent}{}  {}",
                key_hint_active("tui.select.confirm", "save"),
                key_hint_active("tui.select.cancel", "cancel")
            ),
            width,
            "...",
            false,
        ));
        lines
    }

    fn handle_input(&mut self, key_data: &str) {
        let kb = get_keybindings();
        if kb.matches(key_data, "tui.select.confirm") {
            let trimmed = self.input.value().trim().to_owned();
            self.result = Some((!trimmed.is_empty()).then_some(trimmed));
        } else if kb.matches(key_data, "tui.select.cancel") {
            self.cancelled = true;
        } else {
            self.input.handle_input(key_data);
        }
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Label change callback for [`TreeSelectorComponent`].
pub type LabelChangeCallback = Box<dyn FnMut(&str, Option<&str>)>;

/// Bordered session tree viewer and branch navigator (`/tree`).
pub struct TreeSelectorComponent {
    tree_list: Rc<RefCell<TreeList>>,
    search_line: Rc<RefCell<SearchLine>>,
    label_input: Option<Rc<RefCell<LabelInput>>>,
    label_input_container: Rc<RefCell<Container>>,
    tree_container: Rc<RefCell<Container>>,
    on_label_change: Option<LabelChangeCallback>,
    focused: bool,
    container: Container,
}

impl TreeSelectorComponent {
    /// Creates a new tree selector over `tree` positioned at `initial_selected_id` or `current_leaf_id`.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        tree: &[SessionTreeNode],
        current_leaf_id: Option<&str>,
        terminal_height: usize,
        on_select: TreeSelectCallback,
        on_cancel: Box<dyn FnMut()>,
        on_label_change: Option<LabelChangeCallback>,
        on_copy: Option<TreeCopyCallback>,
        initial_selected_id: Option<&str>,
        initial_filter_mode: Option<FilterMode>,
    ) -> Self {
        let theme = current_theme();
        let max_visible_lines = (terminal_height / 2).max(5);
        let mut raw_list = TreeList::new(
            tree,
            current_leaf_id,
            max_visible_lines,
            initial_selected_id,
            initial_filter_mode,
        );
        raw_list.on_select = Some(on_select);
        raw_list.on_cancel = Some(on_cancel);
        raw_list.on_copy = on_copy;

        let tree_list = Rc::new(RefCell::new(raw_list));
        let search_line = Rc::new(RefCell::new(SearchLine {
            focused: false,
            tree_list: Rc::clone(&tree_list),
        }));
        let tree_container = Rc::new(RefCell::new(Container::new()));
        tree_container
            .borrow_mut()
            .add_child(Rc::clone(&tree_list) as SharedComponent);
        let label_input_container = Rc::new(RefCell::new(Container::new()));

        let mut container = Container::new();
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.bold("  Session Tree"),
            1,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(TreeHelp)) as SharedComponent);
        container.add_child(Rc::clone(&search_line) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::clone(&tree_container) as SharedComponent);
        container.add_child(Rc::clone(&label_input_container) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        Self {
            tree_list,
            search_line,
            label_input: None,
            label_input_container,
            tree_container,
            on_label_change,
            focused: false,
            container,
        }
    }

    /// Underlying [`TreeList`] handle.
    #[must_use]
    pub fn tree_list(&self) -> &Rc<RefCell<TreeList>> {
        &self.tree_list
    }

    fn show_label_input(&mut self, entry_id: String, current_label: Option<String>) {
        let mut input = LabelInput::new(entry_id, current_label.as_deref());
        input.set_focused(self.focused);
        let rc = Rc::new(RefCell::new(input));
        self.label_input = Some(Rc::clone(&rc));
        self.search_line.borrow_mut().set_focused(false);
        self.tree_container.borrow_mut().clear();
        let mut label_ctr = self.label_input_container.borrow_mut();
        label_ctr.clear();
        label_ctr.add_child(rc as SharedComponent);
    }

    fn hide_label_input(&mut self) {
        self.label_input = None;
        self.search_line.borrow_mut().set_focused(self.focused);
        self.label_input_container.borrow_mut().clear();
        let mut tree_ctr = self.tree_container.borrow_mut();
        tree_ctr.clear();
        tree_ctr.add_child(Rc::clone(&self.tree_list) as SharedComponent);
    }
}

impl Component for TreeSelectorComponent {
    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.search_line
            .borrow_mut()
            .set_focused(focused && self.label_input.is_none());
        if let Some(input) = &self.label_input {
            input.borrow_mut().set_focused(focused);
        }
    }

    fn captures_viewport_input(&self) -> bool {
        self.label_input.is_none()
    }

    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, key_data: &str) {
        if let Some(label_rc) = self.label_input.clone() {
            let (submitted, cancelled, entry_id) = {
                let mut guard = label_rc.borrow_mut();
                guard.handle_input(key_data);
                (guard.result.take(), guard.cancelled, guard.entry_id.clone())
            };
            if let Some(next_label) = submitted {
                self.tree_list.borrow_mut().update_node_label(
                    &entry_id,
                    next_label.as_deref(),
                    None,
                );
                if let Some(cb) = self.on_label_change.as_mut() {
                    cb(&entry_id, next_label.as_deref());
                }
                self.hide_label_input();
            } else if cancelled {
                self.hide_label_input();
            }
            return;
        }

        self.tree_list.borrow_mut().handle_input(key_data);
        let edit_req = self.tree_list.borrow_mut().pending_label_edit.take();
        if let Some((entry_id, current_label)) = edit_req {
            self.show_label_input(entry_id, current_label);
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

    fn msg_node(id: &str, parent: Option<&str>, role: &str, text: &str) -> SessionTreeNode {
        let message = JsonValue::parse(&format!(
            r#"{{"role":"{role}","content":[{{"type":"text","text":"{text}"}}]}}"#
        ))
        .expect("json");
        SessionTreeNode {
            entry: SessionEntry::Message {
                id: id.to_owned(),
                parent_id: parent.map(str::to_owned),
                timestamp: "2026-01-01T00:00:00Z".to_owned(),
                message,
            },
            children: Vec::new(),
            label: None,
            label_timestamp: None,
        }
    }

    #[test]
    fn renders_branching_tree_and_selects_node() {
        let mut root = msg_node("r", None, "user", "start here");
        let b1 = msg_node("b1", Some("r"), "assistant", "branch one");
        let b2 = msg_node("b2", Some("r"), "assistant", "branch two");
        root.children = vec![b1, b2];

        let chosen = Rc::new(RefCell::new(String::new()));
        let chosen_ref = Rc::clone(&chosen);
        let mut selector = TreeSelectorComponent::new(
            &[root],
            Some("b1"),
            24,
            Box::new(move |id| *chosen_ref.borrow_mut() = id.to_owned()),
            Box::new(|| {}),
            None,
            None,
            None,
            None,
        );

        let out = selector.render(80).join("\n");
        assert!(out.contains("Session Tree"));
        assert!(out.contains("branch one"));
        assert!(out.contains("branch two"));

        selector.handle_input("\r");
        assert_eq!(*chosen.borrow(), "b1");
    }

    /// `compactRawKeys`: the original writes a modifier prefix shared by every key once. At 110
    /// columns the tree help shows `ctrl+←/→` and `ctrl+d/t/u/l/a`; joining before formatting gave
    /// `ctrl+←/ctrl+→` and `ctrl+d/ctrl+t/...`, which is what the live TUI comparison caught.
    #[test]
    fn a_shared_modifier_prefix_is_written_once() {
        let keys = |list: &[&str]| list.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            compact_raw_keys(&keys(&["ctrl+left", "ctrl+right"])),
            "ctrl+left/right"
        );
        assert_eq!(
            compact_raw_keys(&keys(&["ctrl+d", "ctrl+t", "ctrl+u", "ctrl+l", "ctrl+a"])),
            "ctrl+d/t/u/l/a"
        );
        // One key keeps its own spelling.
        assert_eq!(compact_raw_keys(&keys(&["ctrl+x"])), "ctrl+x");
        // No shared prefix: every key keeps its `+`, because a bare suffix would name no key.
        assert_eq!(
            compact_raw_keys(&keys(&["ctrl+o", "shift+ctrl+o"])),
            "ctrl+o/shift+ctrl+o"
        );
        // A prefixless first key cannot donate a prefix.
        assert_eq!(compact_raw_keys(&keys(&["up", "down"])), "up/down");
    }
}
