// Interactive package/resource enablement selector (`/config`), ported from
// `modes/interactive/components/config-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer};
use dpi_tui::components::input::{Input, InputOptions};
use dpi_tui::keybindings::get_keybindings;
use dpi_tui::keys::{Key, matches_key};
use dpi_tui::render_handle::RenderHandle;
use dpi_tui::transform::truncate_to_width;
use dpi_tui::width::visible_width;
use serde_json::{Map, Value as Json};

use crate::config::DEFAULT_CONFIG_DIR_NAME;
use crate::core::source_info::{BUILTIN_PATH_PREFIX, get_resource_path_key};
use crate::core::tools::grep::relative_path;
use crate::modes::interactive::components::keybinding_hints::{
    key_hint_active, raw_key_hint_active,
};
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::current_theme;
use crate::settings_manager::{SettingsManager, SettingsScope};
use crate::utils::paths::{
    PathInputOptions, PathPlatform, is_local_path, resolve_path, shorten_home_path,
};

/// Resource category managed by [`ConfigSelectorComponent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceType {
    Extensions,
    Skills,
    Prompts,
    Themes,
}

impl ResourceType {
    const ALL: [Self; 4] = [Self::Extensions, Self::Skills, Self::Prompts, Self::Themes];

    fn as_key(self) -> &'static str {
        match self {
            Self::Extensions => "extensions",
            Self::Skills => "skills",
            Self::Prompts => "prompts",
            Self::Themes => "themes",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Extensions => "Extensions",
            Self::Skills => "Skills",
            Self::Prompts => "Prompts",
            Self::Themes => "Themes",
        }
    }
}

/// Which settings file the config selector edits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConfigWriteScope {
    #[default]
    Global,
    Project,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataOrigin {
    Package,
    TopLevel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataScope {
    User,
    Project,
    Temporary,
}

impl MetadataScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Temporary => "temporary",
        }
    }

    fn as_settings_scope(self) -> SettingsScope {
        match self {
            Self::Project => SettingsScope::Project,
            Self::User | Self::Temporary => SettingsScope::Global,
        }
    }
}

/// Origin metadata attached to a resolved package/top-level resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathMetadata {
    pub origin: MetadataOrigin,
    pub scope: MetadataScope,
    pub source: String,
    pub base_dir: Option<String>,
}

/// Single resolved resource entry (`extensions`, `skills`, `prompts`, `themes`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedResource {
    pub path: String,
    pub enabled: bool,
    pub metadata: PathMetadata,
}

/// Resolved resource collections for one scope.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedPaths {
    pub extensions: Vec<ResolvedResource>,
    pub skills: Vec<ResolvedResource>,
    pub prompts: Vec<ResolvedResource>,
    pub themes: Vec<ResolvedResource>,
}

/// Paired global + project resolved resource sets handed to [`ConfigSelectorComponent`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopedResolvedPaths {
    pub global: ResolvedPaths,
    pub project: ResolvedPaths,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProjectOverrideState {
    Inherit,
    Load,
    Unload,
}

#[derive(Clone, PartialEq, Eq)]
struct ResourceItem {
    path: String,
    enabled: bool,
    metadata: PathMetadata,
    resource_type: ResourceType,
    display_name: String,
    group_key: String,
    subgroup_key: String,
}

#[derive(Clone)]
struct ResourceSubgroup {
    resource_type: ResourceType,
    label: String,
    items: Vec<ResourceItem>,
}

#[derive(Clone)]
struct ResourceGroup {
    label: String,
    scope: MetadataScope,
    origin: MetadataOrigin,
    source: String,
    subgroups: Vec<ResourceSubgroup>,
}

#[derive(Clone)]
enum FlatEntry {
    Group(usize),
    Subgroup(usize, usize),
    Item(ResourceItem),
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

fn format_base_dir(base_dir: &str) -> String {
    let display = shorten_home_path(base_dir, &home_dir(), current_platform()).replace('\\', "/");
    if display.ends_with('/') {
        display
    } else {
        format!("{display}/")
    }
}

fn get_group_label(metadata: &PathMetadata, agent_dir: &str, config_dir_name: &str) -> String {
    if metadata.origin == MetadataOrigin::Package {
        return format!("{} ({})", metadata.source, metadata.scope.as_str());
    }
    if metadata.source == "builtin" {
        return if metadata.scope == MetadataScope::User {
            "Built-in".to_owned()
        } else {
            "Built-in (project override)".to_owned()
        };
    }
    if metadata.source == "auto" {
        if let Some(base) = metadata.base_dir.as_deref() {
            return if metadata.scope == MetadataScope::User {
                format!("User ({})", format_base_dir(base))
            } else {
                format!("Project ({})", format_base_dir(base))
            };
        }
        return if metadata.scope == MetadataScope::User {
            format!("User ({})", format_base_dir(agent_dir))
        } else {
            format!("Project ({config_dir_name}/)")
        };
    }
    if metadata.scope == MetadataScope::User {
        "User settings".to_owned()
    } else {
        "Project settings".to_owned()
    }
}

fn build_groups(
    resolved: &ResolvedPaths,
    agent_dir: &str,
    config_dir_name: &str,
) -> Vec<ResourceGroup> {
    let mut group_map: HashMap<String, ResourceGroup> = HashMap::new();

    let mut add_slice = |resources: &[ResolvedResource], resource_type: ResourceType| {
        for res in resources {
            let m = &res.metadata;
            let group_key = format!(
                "{}:{}:{}:{}",
                match m.origin {
                    MetadataOrigin::Package => "package",
                    MetadataOrigin::TopLevel => "top-level",
                },
                m.scope.as_str(),
                m.source,
                m.base_dir.as_deref().unwrap_or("")
            );
            let group = group_map
                .entry(group_key.clone())
                .or_insert_with(|| ResourceGroup {
                    label: get_group_label(m, agent_dir, config_dir_name),
                    scope: m.scope,
                    origin: m.origin,
                    source: m.source.clone(),
                    subgroups: Vec::new(),
                });
            let subgroup_key = format!("{group_key}:{}", resource_type.as_key());
            let subgroup = match group
                .subgroups
                .iter_mut()
                .find(|sg| sg.resource_type == resource_type)
            {
                Some(sg) => sg,
                None => {
                    group.subgroups.push(ResourceSubgroup {
                        resource_type,
                        label: resource_type.label().to_owned(),
                        items: Vec::new(),
                    });
                    group.subgroups.last_mut().expect("pushed")
                }
            };

            let p = Path::new(&res.path);
            let file_name = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let parent_folder = p
                .parent()
                .and_then(|par| par.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();

            let display_name = if m.source == "builtin" {
                res.path
                    .strip_prefix(BUILTIN_PATH_PREFIX)
                    .unwrap_or(&res.path)
                    .to_owned()
            } else if resource_type == ResourceType::Extensions && parent_folder != "extensions" {
                format!("{parent_folder}/{file_name}")
            } else if resource_type == ResourceType::Skills && file_name == "SKILL.md" {
                parent_folder
            } else {
                file_name
            };

            subgroup.items.push(ResourceItem {
                path: res.path.clone(),
                enabled: res.enabled,
                metadata: m.clone(),
                resource_type,
                display_name,
                group_key,
                subgroup_key,
            });
        }
    };

    add_slice(&resolved.extensions, ResourceType::Extensions);
    add_slice(&resolved.skills, ResourceType::Skills);
    add_slice(&resolved.prompts, ResourceType::Prompts);
    add_slice(&resolved.themes, ResourceType::Themes);

    let mut groups: Vec<ResourceGroup> = group_map.into_values().collect();
    groups.sort_by(|a, b| {
        let a_pkg = a.origin != MetadataOrigin::Package;
        let b_pkg = b.origin != MetadataOrigin::Package;
        a_pkg
            .cmp(&b_pkg)
            .then_with(|| {
                let a_user = a.scope != MetadataScope::User;
                let b_user = b.scope != MetadataScope::User;
                a_user.cmp(&b_user)
            })
            .then_with(|| a.source.cmp(&b.source))
    });

    for group in &mut groups {
        group.subgroups.sort_by_key(|sg| sg.resource_type);
        for sg in &mut group.subgroups {
            sg.items.sort_by(|a, b| a.display_name.cmp(&b.display_name));
        }
    }
    groups
}

struct ConfigSelectorHeader {
    write_scope: ConfigWriteScope,
    project_mode_available: bool,
    config_dir_name: String,
}

impl Component for ConfigSelectorHeader {
    fn render(&self, width: usize) -> Vec<String> {
        let theme = current_theme();
        let title = theme.bold(if self.write_scope == ConfigWriteScope::Project {
            "Project Local Resources"
        } else {
            "Global Resources"
        });
        let sep = theme.fg("muted", " · ");
        let switch_hint = if self.project_mode_available {
            format!("{}{sep}", key_hint_active("tui.input.tab", "switch mode"))
        } else {
            String::new()
        };
        let action_hint = if self.write_scope == ConfigWriteScope::Project {
            raw_key_hint_active("space", "cycle inherit/+/-")
        } else {
            raw_key_hint_active("space", "toggle")
        };
        let hint = format!(
            "{switch_hint}{action_hint}{sep}{}",
            key_hint_active("tui.select.cancel", "close")
        );
        let spacing = width
            .saturating_sub(visible_width(&title) + visible_width(&hint))
            .max(1);
        let scope_hint = if self.write_scope == ConfigWriteScope::Project {
            theme.fg(
                "muted",
                &format!(
                    "{}/settings.json · inherited global resources are dimmed",
                    self.config_dir_name
                ),
            )
        } else {
            theme.fg(
                "muted",
                &format!("~/{}/agent/settings.json", self.config_dir_name),
            )
        };
        vec![
            truncate_to_width(
                &format!("{title}{}{hint}", " ".repeat(spacing)),
                width,
                "",
                false,
            ),
            truncate_to_width(&scope_hint, width, "", false),
        ]
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Interactive searchable list of resource entries for global/project toggling.
pub struct ResourceList {
    global_groups: Vec<ResourceGroup>,
    project_groups: Vec<ResourceGroup>,
    flat_items: Vec<FlatEntry>,
    filtered_items: Vec<FlatEntry>,
    selected_index: usize,
    search_input: Input,
    focused: bool,
    max_visible: usize,
    settings_manager: Rc<RefCell<SettingsManager>>,
    cwd: String,
    agent_dir: String,
    config_dir_name: String,
    write_scope: ConfigWriteScope,
    inherited_enabled_by_key: HashMap<String, bool>,
}

impl ResourceList {
    fn active_groups(&self) -> &[ResourceGroup] {
        match self.write_scope {
            ConfigWriteScope::Global => &self.global_groups,
            ConfigWriteScope::Project => &self.project_groups,
        }
    }

    fn active_groups_mut(&mut self) -> &mut Vec<ResourceGroup> {
        match self.write_scope {
            ConfigWriteScope::Global => &mut self.global_groups,
            ConfigWriteScope::Project => &mut self.project_groups,
        }
    }

    fn item_key(item: &ResourceItem) -> String {
        format!(
            "{}:{}",
            item.resource_type.as_key(),
            get_resource_path_key(&item.path, current_platform())
        )
    }

    fn build_flat_list(&mut self) {
        let mut flat = Vec::new();
        for (gi, group) in self.active_groups().iter().enumerate() {
            flat.push(FlatEntry::Group(gi));
            for (si, sg) in group.subgroups.iter().enumerate() {
                flat.push(FlatEntry::Subgroup(gi, si));
                for item in &sg.items {
                    flat.push(FlatEntry::Item(item.clone()));
                }
            }
        }
        self.selected_index = flat
            .iter()
            .position(|e| matches!(e, FlatEntry::Item(_)))
            .unwrap_or(0);
        self.flat_items = flat;
    }

    fn filter_items(&mut self, query: &str) {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            self.filtered_items = self.flat_items.clone();
            self.selected_index = self
                .filtered_items
                .iter()
                .position(|e| matches!(e, FlatEntry::Item(_)))
                .unwrap_or(0);
            return;
        }
        let lower = trimmed.to_lowercase();
        let mut match_items: HashSet<(String, ResourceType)> = HashSet::new();
        let mut match_subgroups: HashSet<(usize, usize)> = HashSet::new();
        let mut match_groups: HashSet<usize> = HashSet::new();

        for (gi, g) in self.active_groups().iter().enumerate() {
            for (si, sg) in g.subgroups.iter().enumerate() {
                for item in &sg.items {
                    if item.display_name.to_lowercase().contains(&lower)
                        || item.resource_type.as_key().contains(&lower)
                        || item.path.to_lowercase().contains(&lower)
                    {
                        match_items.insert((item.path.clone(), item.resource_type));
                        match_subgroups.insert((gi, si));
                        match_groups.insert(gi);
                    }
                }
            }
        }

        self.filtered_items = self
            .flat_items
            .iter()
            .filter(|entry| match entry {
                FlatEntry::Group(gi) => match_groups.contains(gi),
                FlatEntry::Subgroup(gi, si) => match_subgroups.contains(&(*gi, *si)),
                FlatEntry::Item(item) => {
                    match_items.contains(&(item.path.clone(), item.resource_type))
                }
            })
            .cloned()
            .collect();
        self.selected_index = self
            .filtered_items
            .iter()
            .position(|e| matches!(e, FlatEntry::Item(_)))
            .unwrap_or(0);
    }

    fn find_next_item(&self, from: usize, dir: isize) -> usize {
        let mut idx = from as isize + dir;
        while idx >= 0 && (idx as usize) < self.filtered_items.len() {
            if matches!(self.filtered_items[idx as usize], FlatEntry::Item(_)) {
                return idx as usize;
            }
            idx += dir;
        }
        from
    }

    fn top_level_base_dir(&self, scope: SettingsScope) -> String {
        match scope {
            SettingsScope::Project => format!("{}/{}", self.cwd, self.config_dir_name),
            SettingsScope::Global => self.agent_dir.clone(),
        }
    }

    fn update_item(&mut self, path: &str, rtype: ResourceType, enabled: bool) {
        for entry in &mut self.flat_items {
            if let FlatEntry::Item(it) = entry
                && it.path == path
                && it.resource_type == rtype
            {
                it.enabled = enabled;
            }
        }
        for entry in &mut self.filtered_items {
            if let FlatEntry::Item(it) = entry
                && it.path == path
                && it.resource_type == rtype
            {
                it.enabled = enabled;
            }
        }
        for group in self.active_groups_mut() {
            for sg in &mut group.subgroups {
                for it in &mut sg.items {
                    if it.path == path && it.resource_type == rtype {
                        it.enabled = enabled;
                    }
                }
            }
        }
    }

    fn is_inherited_global(&self, item: &ResourceItem) -> bool {
        item.metadata.scope == MetadataScope::User
            || self
                .inherited_enabled_by_key
                .contains_key(&Self::item_key(item))
    }

    fn inherited_enabled(&self, item: &ResourceItem) -> bool {
        self.inherited_enabled_by_key
            .get(&Self::item_key(item))
            .copied()
            .unwrap_or(item.metadata.scope != MetadataScope::User || item.enabled)
    }

    fn project_override_state(&self, item: &ResourceItem) -> ProjectOverrideState {
        if self.write_scope != ConfigWriteScope::Project {
            return ProjectOverrideState::Inherit;
        }
        let mgr = self.settings_manager.borrow();
        let proj = mgr.project_settings();
        let key = item.resource_type.as_key();

        if item.metadata.origin == MetadataOrigin::TopLevel {
            let entries = string_vec_field(proj, key);
            let base = item
                .metadata
                .base_dir
                .as_deref()
                .unwrap_or_else(|| &self.agent_dir);
            let rel_project =
                relative_path(&self.top_level_base_dir(SettingsScope::Project), &item.path);
            let rel_base = relative_path(base, &item.path);
            let patterns: HashSet<String> = [item.path.clone(), rel_project, rel_base]
                .into_iter()
                .collect();
            return override_state_from_entries(&entries, &patterns, false);
        }

        let Some(pkg) = proj
            .get("packages")
            .and_then(Json::as_array)
            .and_then(|arr| {
                arr.iter().find(|entry| {
                    let src = match entry {
                        Json::String(s) => s.as_str(),
                        Json::Object(o) => o.get("source").and_then(Json::as_str).unwrap_or(""),
                        _ => "",
                    };
                    self.package_source_matches(
                        &item.metadata.source,
                        item.metadata.scope.as_settings_scope(),
                        src,
                        SettingsScope::Project,
                    )
                })
            })
        else {
            return ProjectOverrideState::Inherit;
        };
        let Json::Object(obj) = pkg else {
            return ProjectOverrideState::Inherit;
        };
        let Some(arr) = obj.get(key).and_then(Json::as_array) else {
            return ProjectOverrideState::Inherit;
        };
        let entries: Vec<String> = arr
            .iter()
            .filter_map(Json::as_str)
            .map(str::to_owned)
            .collect();
        let autoload_not_false = obj.get("autoload").and_then(Json::as_bool) != Some(false);
        let pattern = self.package_resource_pattern(item);
        override_state_from_entries(
            &entries,
            &[pattern].into_iter().collect(),
            autoload_not_false,
        )
    }

    fn package_source_matches(
        &self,
        left_src: &str,
        left_scope: SettingsScope,
        right_src: &str,
        right_scope: SettingsScope,
    ) -> bool {
        if left_src == right_src {
            return true;
        }
        if !is_local_path(left_src) || !is_local_path(right_src) {
            return false;
        }
        let opts = PathInputOptions {
            trim: true,
            expand_tilde: Some(true),
            home_dir: None,
            strip_at_prefix: false,
            normalize_unicode_spaces: false,
        };
        resolve_path(left_src, &self.top_level_base_dir(left_scope), &opts)
            == resolve_path(right_src, &self.top_level_base_dir(right_scope), &opts)
    }

    fn package_resource_pattern(&self, item: &ResourceItem) -> String {
        let base = item.metadata.base_dir.clone().unwrap_or_else(|| {
            Path::new(&item.path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        relative_path(&base, &item.path)
    }

    fn resource_pattern(&self, item: &ResourceItem) -> String {
        if item.metadata.source == "builtin" {
            return item.path.clone();
        }
        let base =
            item.metadata.base_dir.clone().unwrap_or_else(|| {
                self.top_level_base_dir(item.metadata.scope.as_settings_scope())
            });
        relative_path(&base, &item.path)
    }

    fn toggle_resource(&mut self, item: &ResourceItem) -> Option<bool> {
        if self.write_scope == ConfigWriteScope::Project {
            let current = self.project_override_state(item);
            let inherited = self.inherited_enabled(item);
            let next = match current {
                ProjectOverrideState::Inherit => {
                    if inherited {
                        ProjectOverrideState::Unload
                    } else {
                        ProjectOverrideState::Load
                    }
                }
                ProjectOverrideState::Unload => {
                    if inherited {
                        ProjectOverrideState::Load
                    } else {
                        ProjectOverrideState::Inherit
                    }
                }
                ProjectOverrideState::Load => {
                    if inherited {
                        ProjectOverrideState::Inherit
                    } else {
                        ProjectOverrideState::Unload
                    }
                }
            };
            self.set_project_override(item, next).ok()?;
            return Some(match next {
                ProjectOverrideState::Inherit => inherited,
                ProjectOverrideState::Load => true,
                ProjectOverrideState::Unload => false,
            });
        }

        let next_enabled = !item.enabled;
        let scope = item.metadata.scope.as_settings_scope();
        let key = item.resource_type.as_key();
        let pattern = self.resource_pattern(item);
        let enable_pattern = format!("+{pattern}");
        let disable_pattern = format!("-{pattern}");

        let mut mgr = self.settings_manager.borrow_mut();
        if item.metadata.origin == MetadataOrigin::TopLevel {
            let doc = match scope {
                SettingsScope::Project => mgr.project_settings().clone(),
                SettingsScope::Global => mgr.global_settings().clone(),
            };
            let mut updated: Vec<String> = string_vec_field(&doc, key)
                .into_iter()
                .filter(|entry| pattern_target(entry) != pattern)
                .collect();
            updated.push(if next_enabled {
                enable_pattern
            } else {
                disable_pattern
            });
            let json_val = Json::Array(updated.into_iter().map(Json::String).collect());
            if scope == SettingsScope::Project {
                let _ = mgr.set_project(key, json_val);
            } else {
                mgr.set_global(key, json_val);
            }
        } else {
            let doc = match scope {
                SettingsScope::Project => mgr.project_settings().clone(),
                SettingsScope::Global => mgr.global_settings().clone(),
            };
            let mut packages = doc
                .get("packages")
                .and_then(Json::as_array)
                .cloned()
                .unwrap_or_default();
            if let Some(pkg) = packages.iter_mut().find(|entry| match entry {
                Json::String(s) => s == &item.metadata.source,
                Json::Object(o) => {
                    o.get("source").and_then(Json::as_str) == Some(&item.metadata.source)
                }
                _ => false,
            }) {
                let pkg_pattern = self.package_resource_pattern(item);
                let mut obj = match pkg {
                    Json::String(s) => {
                        let mut m = Map::new();
                        m.insert("source".to_owned(), Json::String(s.clone()));
                        m
                    }
                    Json::Object(o) => o.clone(),
                    _ => Map::new(),
                };
                let mut updated: Vec<String> = obj
                    .get(key)
                    .and_then(Json::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Json::as_str)
                            .filter(|p| pattern_target(p) != pkg_pattern)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                updated.push(if next_enabled {
                    format!("+{pkg_pattern}")
                } else {
                    format!("-{pkg_pattern}")
                });
                obj.insert(
                    key.to_owned(),
                    Json::Array(updated.into_iter().map(Json::String).collect()),
                );
                *pkg = Json::Object(obj);
                let val = Json::Array(packages);
                if scope == SettingsScope::Project {
                    let _ = mgr.set_project("packages", val);
                } else {
                    mgr.set_global("packages", val);
                }
            }
        }
        Some(next_enabled)
    }

    fn set_project_override(
        &self,
        item: &ResourceItem,
        state: ProjectOverrideState,
    ) -> Result<(), String> {
        let mut mgr = self.settings_manager.borrow_mut();
        let key = item.resource_type.as_key();
        let proj = mgr.project_settings().clone();
        if item.metadata.origin == MetadataOrigin::TopLevel {
            let pattern = if self.is_inherited_global(item) {
                item.path.clone()
            } else {
                self.resource_pattern(item)
            };
            let mut updated: Vec<String> = string_vec_field(&proj, key)
                .into_iter()
                .filter(|entry| pattern_target(entry) != pattern)
                .collect();
            if state != ProjectOverrideState::Inherit {
                if self.is_inherited_global(item)
                    && item.metadata.source != "builtin"
                    && !updated.contains(&pattern)
                {
                    updated.push(pattern.clone());
                }
                let prefix = if state == ProjectOverrideState::Load {
                    "+"
                } else {
                    "-"
                };
                updated.push(format!("{prefix}{pattern}"));
            }
            return mgr.set_project(
                key,
                Json::Array(updated.into_iter().map(Json::String).collect()),
            );
        }

        let mut packages = proj
            .get("packages")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        let idx = packages.iter().position(|entry| {
            let src = match entry {
                Json::String(s) => s.as_str(),
                Json::Object(o) => o.get("source").and_then(Json::as_str).unwrap_or(""),
                _ => "",
            };
            self.package_source_matches(
                &item.metadata.source,
                item.metadata.scope.as_settings_scope(),
                src,
                SettingsScope::Project,
            )
        });
        let pkg_idx = match idx {
            Some(i) => i,
            None => {
                if state == ProjectOverrideState::Inherit {
                    return Err("no override".to_owned());
                }
                let mut m = Map::new();
                m.insert(
                    "source".to_owned(),
                    Json::String(item.metadata.source.clone()),
                );
                m.insert("autoload".to_owned(), Json::Bool(false));
                packages.push(Json::Object(m));
                packages.len() - 1
            }
        };
        let mut obj = match &packages[pkg_idx] {
            Json::String(s) => {
                let mut m = Map::new();
                m.insert("source".to_owned(), Json::String(s.clone()));
                m
            }
            Json::Object(o) => o.clone(),
            _ => return Err("invalid package entry".to_owned()),
        };
        let pattern = self.package_resource_pattern(item);
        let mut updated: Vec<String> = obj
            .get(key)
            .and_then(Json::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Json::as_str)
                    .filter(|p| pattern_target(p) != pattern)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if state != ProjectOverrideState::Inherit {
            let prefix = if state == ProjectOverrideState::Load {
                "+"
            } else {
                "-"
            };
            updated.push(format!("{prefix}{pattern}"));
        }
        if updated.is_empty() {
            obj.remove(key);
        } else {
            obj.insert(
                key.to_owned(),
                Json::Array(updated.into_iter().map(Json::String).collect()),
            );
        }
        let has_filters = ResourceType::ALL
            .iter()
            .any(|rt| obj.contains_key(rt.as_key()));
        if !has_filters {
            if obj.get("autoload").and_then(Json::as_bool) == Some(false) {
                packages.remove(pkg_idx);
            } else if let Some(src) = obj.get("source").cloned() {
                packages[pkg_idx] = src;
            }
        } else {
            packages[pkg_idx] = Json::Object(obj);
        }
        mgr.set_project("packages", Json::Array(packages))
    }
}

fn string_vec_field(doc: &Json, key: &str) -> Vec<String> {
    doc.get(key)
        .and_then(Json::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Json::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn pattern_target(entry: &str) -> &str {
    entry
        .strip_prefix('!')
        .or_else(|| entry.strip_prefix('+'))
        .or_else(|| entry.strip_prefix('-'))
        .unwrap_or(entry)
}

fn override_state_from_entries(
    entries: &[String],
    patterns: &HashSet<String>,
    empty_array_is_unload: bool,
) -> ProjectOverrideState {
    if entries.is_empty() && empty_array_is_unload {
        return ProjectOverrideState::Unload;
    }
    let mut state = ProjectOverrideState::Inherit;
    for entry in entries {
        if !patterns.contains(pattern_target(entry)) {
            continue;
        }
        state = if entry.starts_with('!') || entry.starts_with('-') {
            ProjectOverrideState::Unload
        } else {
            ProjectOverrideState::Load
        };
    }
    state
}

impl Component for ResourceList {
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

        if self.filtered_items.is_empty() {
            lines.push(theme.fg("muted", "  No resources found"));
            return lines;
        }

        let len = self.filtered_items.len();
        let start_index = len
            .saturating_sub(self.max_visible)
            .min(self.selected_index.saturating_sub(self.max_visible / 2));
        let end_index = (start_index + self.max_visible).min(len);
        let groups = self.active_groups();

        for (i, entry) in self
            .filtered_items
            .iter()
            .enumerate()
            .take(end_index)
            .skip(start_index)
        {
            let is_selected = i == self.selected_index;
            match entry {
                FlatEntry::Group(gi) => {
                    let g = &groups[*gi];
                    let inherited = self.write_scope == ConfigWriteScope::Project
                        && g.scope == MetadataScope::User;
                    let label = theme.bold(&format!(
                        "{}{}",
                        g.label,
                        if inherited {
                            " · inherited global"
                        } else {
                            ""
                        }
                    ));
                    let color = if inherited { "dim" } else { "accent" };
                    lines.push(truncate_to_width(
                        &format!("  {}", theme.fg(color, &label)),
                        width,
                        "",
                        false,
                    ));
                }
                FlatEntry::Subgroup(gi, si) => {
                    let g = &groups[*gi];
                    let sg = &g.subgroups[*si];
                    let color = if self.write_scope == ConfigWriteScope::Project
                        && g.scope == MetadataScope::User
                    {
                        "dim"
                    } else {
                        "muted"
                    };
                    lines.push(truncate_to_width(
                        &format!("    {}", theme.fg(color, &sg.label)),
                        width,
                        "",
                        false,
                    ));
                }
                FlatEntry::Item(item) => {
                    let cursor = if is_selected { "> " } else { "  " };
                    let state = self.project_override_state(item);
                    let dimmed = self.write_scope == ConfigWriteScope::Project
                        && self.is_inherited_global(item)
                        && state == ProjectOverrideState::Inherit;
                    let checkbox = if self.write_scope == ConfigWriteScope::Project {
                        match state {
                            ProjectOverrideState::Load => theme.fg("success", "[+]"),
                            ProjectOverrideState::Unload => theme.fg("warning", "[-]"),
                            ProjectOverrideState::Inherit => {
                                theme.fg("dim", if item.enabled { "[x]" } else { "[ ]" })
                            }
                        }
                    } else if item.enabled {
                        theme.fg("success", "[x]")
                    } else {
                        theme.fg("dim", "[ ]")
                    };
                    let suffix = if self.write_scope != ConfigWriteScope::Project {
                        String::new()
                    } else {
                        match state {
                            ProjectOverrideState::Load => theme.fg("muted", "  project load"),
                            ProjectOverrideState::Unload => theme.fg("muted", "  project unload"),
                            ProjectOverrideState::Inherit if self.is_inherited_global(item) => {
                                theme.fg("dim", "  inherited global")
                            }
                            ProjectOverrideState::Inherit => String::new(),
                        }
                    };
                    let name_text = if is_selected && !dimmed {
                        theme.bold(&item.display_name)
                    } else {
                        item.display_name.clone()
                    };
                    let name = if dimmed {
                        theme.fg("dim", &name_text)
                    } else {
                        name_text
                    };
                    lines.push(truncate_to_width(
                        &format!("{cursor}    {checkbox} {name}{suffix}"),
                        width,
                        "...",
                        false,
                    ));
                }
            }
        }

        if start_index > 0 || end_index < len {
            let item_count = self
                .filtered_items
                .iter()
                .filter(|e| matches!(e, FlatEntry::Item(_)))
                .count();
            let current_item_index = self.filtered_items[..self.selected_index]
                .iter()
                .filter(|e| matches!(e, FlatEntry::Item(_)))
                .count()
                + 1;
            lines.push(theme.fg("dim", &format!("  ({current_item_index}/{item_count})")));
        }
        lines
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Bordered interactive package/resource configuration dialog (`/config`).
pub struct ConfigSelectorComponent {
    header: Rc<RefCell<ConfigSelectorHeader>>,
    list: Rc<RefCell<ResourceList>>,
    write_scope: ConfigWriteScope,
    project_mode_available: bool,
    on_close: Box<dyn FnMut()>,
    on_exit: Box<dyn FnMut()>,
    render_handle: Option<RenderHandle>,
    focused: bool,
    container: Container,
}

impl ConfigSelectorComponent {
    /// Creates a config selector from `resolved_paths` backed by `settings_manager`.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        resolved_paths: &ScopedResolvedPaths,
        settings_manager: Rc<RefCell<SettingsManager>>,
        cwd: impl Into<String>,
        agent_dir: impl Into<String>,
        on_close: Box<dyn FnMut()>,
        on_exit: Box<dyn FnMut()>,
        render_handle: Option<RenderHandle>,
        terminal_height: Option<usize>,
        write_scope: ConfigWriteScope,
        project_mode_available: bool,
    ) -> Self {
        let cwd_str = cwd.into();
        let agent_dir_str = agent_dir.into();
        let config_dir_name = DEFAULT_CONFIG_DIR_NAME.to_owned();
        let global_groups = build_groups(&resolved_paths.global, &agent_dir_str, &config_dir_name);
        let project_groups =
            build_groups(&resolved_paths.project, &agent_dir_str, &config_dir_name);

        let mut inherited_map = HashMap::new();
        for g in &global_groups {
            for sg in &g.subgroups {
                for item in &sg.items {
                    inherited_map.insert(ResourceList::item_key(item), item.enabled);
                }
            }
        }

        let chrome = 8usize;
        let max_visible = terminal_height.unwrap_or(24).saturating_sub(chrome).max(5);
        let mut raw_list = ResourceList {
            global_groups,
            project_groups,
            flat_items: Vec::new(),
            filtered_items: Vec::new(),
            selected_index: 0,
            search_input: Input::new(InputOptions::default()),
            focused: false,
            max_visible,
            settings_manager,
            cwd: cwd_str,
            agent_dir: agent_dir_str,
            config_dir_name: config_dir_name.clone(),
            write_scope,
            inherited_enabled_by_key: inherited_map,
        };
        raw_list.build_flat_list();
        raw_list.filtered_items = raw_list.flat_items.clone();

        let header = Rc::new(RefCell::new(ConfigSelectorHeader {
            write_scope,
            project_mode_available,
            config_dir_name,
        }));
        let list = Rc::new(RefCell::new(raw_list));

        let mut container = Container::new();
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::clone(&header) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::clone(&list) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        Self {
            header,
            list,
            write_scope,
            project_mode_available,
            on_close,
            on_exit,
            render_handle,
            focused: false,
            container,
        }
    }

    /// Underlying [`ResourceList`] handle.
    #[must_use]
    pub fn resource_list(&self) -> &Rc<RefCell<ResourceList>> {
        &self.list
    }

    fn switch_write_scope(&mut self) {
        self.write_scope = match self.write_scope {
            ConfigWriteScope::Global => ConfigWriteScope::Project,
            ConfigWriteScope::Project => ConfigWriteScope::Global,
        };
        self.header.borrow_mut().write_scope = self.write_scope;
        let mut list = self.list.borrow_mut();
        list.write_scope = self.write_scope;
        list.build_flat_list();
        let q = list.search_input.value().to_owned();
        list.filter_items(&q);
        if let Some(h) = &self.render_handle {
            h.request_render();
        }
    }
}

impl Component for ConfigSelectorComponent {
    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.list.borrow_mut().set_focused(focused);
    }

    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if kb.matches(data, "tui.select.up") {
            let mut list = self.list.borrow_mut();
            list.selected_index = list.find_next_item(list.selected_index, -1);
            return;
        }
        if kb.matches(data, "tui.select.down") {
            let mut list = self.list.borrow_mut();
            list.selected_index = list.find_next_item(list.selected_index, 1);
            return;
        }
        if kb.matches(data, "tui.select.pageUp") {
            let mut list = self.list.borrow_mut();
            let mut target = list.selected_index.saturating_sub(list.max_visible);
            while target < list.filtered_items.len()
                && !matches!(list.filtered_items[target], FlatEntry::Item(_))
            {
                target += 1;
            }
            if target < list.filtered_items.len() {
                list.selected_index = target;
            }
            return;
        }
        if kb.matches(data, "tui.select.pageDown") {
            let mut list = self.list.borrow_mut();
            if !list.filtered_items.is_empty() {
                let mut target =
                    (list.selected_index + list.max_visible).min(list.filtered_items.len() - 1);
                loop {
                    if matches!(list.filtered_items[target], FlatEntry::Item(_)) {
                        list.selected_index = target;
                        break;
                    }
                    if target == 0 {
                        break;
                    }
                    target -= 1;
                }
            }
            return;
        }
        if kb.matches(data, "tui.select.cancel") {
            (self.on_close)();
            return;
        }
        if matches_key(data, &Key::ctrl("c")) {
            (self.on_exit)();
            return;
        }
        if kb.matches(data, "tui.input.tab") && self.project_mode_available {
            self.switch_write_scope();
            return;
        }
        if data == " " || kb.matches(data, "tui.select.confirm") {
            let mut list = self.list.borrow_mut();
            let selected = list.filtered_items.get(list.selected_index).cloned();
            if let Some(FlatEntry::Item(item)) = selected
                && (self.write_scope == ConfigWriteScope::Project
                    || item.metadata.scope != MetadataScope::Project)
                && let Some(new_enabled) = list.toggle_resource(&item)
            {
                list.update_item(&item.path, item.resource_type, new_enabled);
                if let Some(h) = &self.render_handle {
                    h.request_render();
                }
            }
            return;
        }

        let mut list = self.list.borrow_mut();
        let prev = list.search_input.value().to_owned();
        list.search_input.handle_input(data);
        let next = list.search_input.value().to_owned();
        if next != prev {
            list.filter_items(&next);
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
    use crate::settings_manager::InMemorySettingsStorage;

    #[test]
    fn groups_and_toggles_extension_enablement_in_global_settings() {
        let storage = Box::new(InMemorySettingsStorage::new());
        let mgr = Rc::new(RefCell::new(SettingsManager::new(storage, true)));
        let paths = ScopedResolvedPaths {
            global: ResolvedPaths {
                extensions: vec![ResolvedResource {
                    path: "/home/user/.dpi/agent/extensions/my-ext/index.ts".to_owned(),
                    enabled: true,
                    metadata: PathMetadata {
                        origin: MetadataOrigin::TopLevel,
                        scope: MetadataScope::User,
                        source: "auto".to_owned(),
                        base_dir: Some("/home/user/.dpi/agent".to_owned()),
                    },
                }],
                ..ResolvedPaths::default()
            },
            project: ResolvedPaths::default(),
        };

        let mut comp = ConfigSelectorComponent::new(
            &paths,
            Rc::clone(&mgr),
            "/repo",
            "/home/user/.dpi/agent",
            Box::new(|| {}),
            Box::new(|| {}),
            None,
            Some(24),
            ConfigWriteScope::Global,
            true,
        );
        let out = comp.render(80).join("\n");
        assert!(out.contains("Global Resources"));
        assert!(out.contains("my-ext/index.ts"));

        comp.handle_input(" ");
        let out_after = comp.render(80).join("\n");
        assert!(out_after.contains("[ ]"));
    }
}
