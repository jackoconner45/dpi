// The interactive transcript's startup header.
//
// Ported from `interactive-mode.ts`'s header block (`shouldShowStartupHeader`,
// `shouldShowStartupDetails`, the `BuiltInHeader` composition) and `showLoadedResources`. The header
// is built from closures rather than a fixed string: the logo, the key hints and the loaded-resource
// listing all bake theme colours into their text, and the original rebuilds them when the theme
// changes. `ThemedText` is what performs that rebuild.
//
// The listing keeps the original's section names and formatting. What it does not keep is the
// package/scope grouping (`buildScopeGroups`/`formatScopeGroups`): those read a `SourceInfo` that the
// port's `Skill`, `PromptTemplate` and `ContextFile` do not carry, so every resource is listed as a
// local one. The deviation is stated where the section is built.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Spacer, Text};

use crate::modes::interactive::components::dpi_logo::{
    dpi_logo_lines, dpi_wordmark, supports_dpi_logo,
};
use crate::modes::interactive::components::keybinding_hints::{
    KeyTextFormatOptions, format_key_text, key_hint_with, key_text, raw_key_hint_with,
};
use crate::modes::interactive::components::leaves::ThemedText;
use crate::modes::interactive::components::settings_selector::QuietStartup;
use crate::modes::interactive::theme::theme::Theme;
use crate::utils::paths::{PathPlatform, get_cwd_relative_path, shorten_home_path};

/// Which startup blocks the settings ask for.
///
/// The original has two independent questions: `quietStartup: true` hides the header, and
/// `quietStartup: "header"` hides only the details. `--verbose` overrides both, which is why the two
/// answers are computed together rather than at each call site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartupVisibility {
    /// Whether the logo, version and key hints are drawn.
    pub show_header: bool,
    /// Whether the model scope and the loaded-resource listing are drawn.
    pub show_details: bool,
}

/// `shouldShowStartupHeader` and `shouldShowStartupDetails`, as one decision.
#[must_use]
pub fn startup_visibility(verbose: bool, quiet_startup: QuietStartup) -> StartupVisibility {
    StartupVisibility {
        show_header: verbose || quiet_startup != QuietStartup::True,
        show_details: verbose || quiet_startup == QuietStartup::False,
    }
}

/// The key-hint block: the expanded list, or the compact one the original starts with.
///
/// `expanded` is `options.verbose || toolOutputExpanded`, the original's `getStartupExpansionState`.
#[must_use]
pub fn startup_instructions(theme: &Theme, expanded: bool) -> String {
    if expanded {
        expanded_instructions(theme)
    } else {
        compact_instructions(theme)
    }
}

fn expanded_instructions(theme: &Theme) -> String {
    let hint = |binding: &str, description: &str| key_hint_with(theme, binding, description);
    let raw = |key: &str, description: &str| raw_key_hint_with(theme, key, description);
    [
        hint("app.interrupt", "to interrupt"),
        hint("app.clear", "to clear"),
        raw(&format!("{} twice", key_text("app.clear")), "to exit"),
        hint("app.exit", "to exit (empty)"),
        hint("app.suspend", "to suspend"),
        hint("tui.editor.deleteToLineEnd", "to delete to end"),
        hint("app.thinking.cycle", "to cycle thinking level"),
        raw(
            &format!(
                "{}/{}",
                key_text("app.model.cycleForward"),
                key_text("app.model.cycleBackward")
            ),
            "to cycle models",
        ),
        hint("app.model.select", "to select model"),
        hint("app.tools.expand", "to expand tools"),
        hint("app.thinking.toggle", "to expand thinking"),
        hint("app.editor.external", "for external editor"),
        raw("/", "for commands"),
        raw("!", "to run bash"),
        raw("!!", "to run bash (no context)"),
        hint("app.message.followUp", "to queue follow-up"),
        hint("app.message.dequeue", "to edit all queued messages"),
        hint(
            "app.clipboard.pasteImage",
            "to paste files on macOS, images, or text",
        ),
        raw("drop files", "to attach"),
    ]
    .join("\n")
}

fn compact_instructions(theme: &Theme) -> String {
    let hint = |binding: &str, description: &str| key_hint_with(theme, binding, description);
    [
        hint("app.interrupt", "interrupt"),
        raw_key_hint_with(
            theme,
            &format!("{}/{}", key_text("app.clear"), key_text("app.exit")),
            "clear/exit",
        ),
        raw_key_hint_with(theme, "/", "commands"),
        raw_key_hint_with(theme, "!", "bash"),
        hint("app.tools.expand", "more"),
    ]
    .join(&theme.fg("muted", " · "))
}

/// A header body: the logo (or wordmark) with the version, the hints, and the onboarding lines.
#[must_use]
pub fn header_text(
    version: &str,
    theme: &Theme,
    expanded: bool,
    show_details: bool,
    show_logo: bool,
) -> String {
    let with_logo = |hints: &str| {
        if show_logo {
            let [top, bottom] = dpi_logo_lines();
            format!(
                "{} {}\n{} {}",
                top,
                theme.fg("dim", &format!("v{version}")),
                bottom,
                hints
            )
        } else {
            format!(
                "{} {}\n{hints}",
                dpi_wordmark(),
                theme.fg("dim", &format!("v{version}"))
            )
        }
    };
    let onboarding = theme.fg(
        "dim",
        "dpi can explain its own features and look up its docs. Ask it how to use or extend dpi.",
    );
    if expanded {
        format!(
            "{}\n\n{onboarding}",
            with_logo(&expanded_instructions(theme))
        )
    } else {
        let compact_onboarding = theme.fg(
            "dim",
            &format!(
                "Press {} to show full startup help{}.",
                key_text("app.tools.expand"),
                if show_details {
                    " and loaded resources"
                } else {
                    ""
                }
            ),
        );
        format!(
            "{}\n{compact_onboarding}\n\n{onboarding}",
            with_logo(&compact_instructions(theme))
        )
    }
}

/// Text that redraws from one of two builders depending on an expansion flag.
///
/// The original's `ExpandableText`: the builder reads the flag, so toggling it is one `invalidate`.
pub struct ExpandableText {
    expanded: Rc<Cell<bool>>,
    text: ThemedText,
}

impl ExpandableText {
    /// A block whose collapsed and expanded bodies are built on demand.
    #[must_use]
    pub fn new(
        collapsed: Rc<dyn Fn() -> String>,
        expanded: Rc<dyn Fn() -> String>,
        start_expanded: bool,
        padding_x: usize,
        padding_y: usize,
    ) -> Self {
        let state = Rc::new(Cell::new(start_expanded));
        let read = Rc::clone(&state);
        let build: Rc<dyn Fn() -> String> =
            Rc::new(move || if read.get() { expanded() } else { collapsed() });
        Self {
            expanded: state,
            text: ThemedText::with_padding(build, padding_x, padding_y),
        }
    }

    /// Sets the flag and marks the text stale; the next render rebuilds it.
    pub fn set_expanded(&mut self, expanded: bool) {
        self.expanded.set(expanded);
        self.text.invalidate();
    }

    /// Whether the expanded body is showing.
    #[must_use]
    pub fn is_expanded(&self) -> bool {
        self.expanded.get()
    }
}

impl Component for ExpandableText {
    fn render(&self, width: usize) -> Vec<String> {
        self.text.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        self.text.handle_input(data);
    }

    fn invalidate(&mut self) {
        self.text.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// The header container's children: the original's spacer, header, spacer, or nothing at all.
///
/// `show_header` false is the silenced case: the original adds an empty `Text` of zero padding so a
/// later theme change has a component to replace, and this keeps the same shape.
#[must_use]
pub fn header_children(
    version: &str,
    theme: Arc<Theme>,
    expanded: bool,
    visibility: StartupVisibility,
    show_logo: bool,
) -> Vec<SharedComponent> {
    if !visibility.show_header {
        return vec![Rc::new(std::cell::RefCell::new(Text::new(
            String::new(),
            0,
            0,
            None,
        ))) as SharedComponent];
    }
    let show_details = visibility.show_details;
    let theme_for_text = Arc::clone(&theme);
    let version = version.to_owned();
    let version_for_expanded = version.clone();
    let theme_for_expanded = Arc::clone(&theme);
    let header: SharedComponent = Rc::new(std::cell::RefCell::new(ExpandableText::new(
        Rc::new(move || header_text(&version, &theme_for_text, false, show_details, show_logo)),
        Rc::new(move || {
            header_text(
                &version_for_expanded,
                &theme_for_expanded,
                true,
                show_details,
                show_logo,
            )
        }),
        expanded,
        1,
        0,
    )));
    vec![
        Rc::new(std::cell::RefCell::new(Spacer::new(1))) as SharedComponent,
        header,
        Rc::new(std::cell::RefCell::new(Spacer::new(1))) as SharedComponent,
    ]
}

/// The `Model scope:` notice the header shows under the hints.
#[must_use]
pub fn model_scope_notice(
    scoped: &[(String, Option<String>)],
    cycle_keys: &str,
    theme: &Theme,
    visibility: StartupVisibility,
) -> Option<String> {
    if scoped.is_empty() || !visibility.show_details {
        return None;
    }
    let models = scoped
        .iter()
        .map(|(id, level)| match level {
            Some(level) => format!("{id}:{level}"),
            None => id.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let cycle_hint = if cycle_keys.is_empty() {
        String::new()
    } else {
        theme.fg(
            "muted",
            &format!(
                " ({} to cycle)",
                format_key_text(cycle_keys, KeyTextFormatOptions { capitalize: true })
            ),
        )
    };
    Some(theme.fg("dim", &format!("Model scope: {models}{cycle_hint}")))
}

/// What a session actually loaded, in the shape the listing needs.
///
/// The paths are raw and the formatter shortens them, because the original does the same: the cwd and
/// home directory decide what a displayed path looks like, not the loader.
#[derive(Clone, Debug, Default)]
pub struct LoadedResources {
    /// Context files, in load order.
    pub context_files: Vec<String>,
    /// Skill names.
    pub skills: Vec<String>,
    /// Prompt template names, without the slash.
    pub prompts: Vec<String>,
    /// Extension file paths.
    pub extensions: Vec<String>,
    /// Warning blocks: a title and the lines under it.
    pub diagnostics: Vec<(String, Vec<String>)>,
}

/// The loaded-resource block, as the children of the listing container.
///
/// A section is only added when it has entries, and every section is followed by a spacer, exactly as
/// `addLoadedSection` does. `expanded` chooses the long body.
#[must_use]
pub fn loaded_resource_children(
    resources: &LoadedResources,
    cwd: &str,
    home_dir: &str,
    platform: PathPlatform,
    theme: Arc<Theme>,
    expanded: bool,
) -> Vec<SharedComponent> {
    let mut out: Vec<SharedComponent> = Vec::new();
    let section = |title: &str, collapsed: String, long: String, out: &mut Vec<SharedComponent>| {
        let theme = Arc::clone(&theme);
        let heading = theme.fg("mdHeading", &format!("[{title}]"));
        let expanded_heading = heading.clone();
        let block: SharedComponent = Rc::new(std::cell::RefCell::new(ExpandableText::new(
            Rc::new(move || format!("{heading}\n{collapsed}")),
            Rc::new(move || format!("{expanded_heading}\n{long}")),
            expanded,
            0,
            0,
        )));
        out.push(block);
        out.push(Rc::new(std::cell::RefCell::new(Spacer::new(1))) as SharedComponent);
    };

    if !resources.context_files.is_empty() {
        let compact = compact_list(
            &resources
                .context_files
                .iter()
                .map(|path| format_context_path(path, cwd, home_dir, platform))
                .collect::<Vec<_>>(),
            false,
        );
        let long = resources
            .context_files
            .iter()
            .map(|path| {
                theme.fg(
                    "dim",
                    &format!("  {}", format_context_path(path, cwd, home_dir, platform)),
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        out.push(Rc::new(std::cell::RefCell::new(Spacer::new(1))) as SharedComponent);
        section("Context", compact, long, &mut out);
    }

    if !resources.skills.is_empty() {
        let compact = compact_list(&resources.skills, true);
        let long = scope_lines(&resources.skills, &theme, |name| name.to_owned());
        section("Skills", compact, long, &mut out);
    }

    if !resources.prompts.is_empty() {
        let compact = compact_list(
            &resources
                .prompts
                .iter()
                .map(|name| format!("/{name}"))
                .collect::<Vec<_>>(),
            true,
        );
        let long = scope_lines(&resources.prompts, &theme, |name| format!("/{name}"));
        section("Prompts", compact, long, &mut out);
    }

    if !resources.extensions.is_empty() {
        let compact = compact_list(&compact_extension_labels(&resources.extensions), true);
        let long = scope_lines(&resources.extensions, &theme, |path| {
            format_extension_display_path(path, home_dir, platform)
        });
        section("Extensions", compact, long, &mut out);
    }

    for (title, lines) in &resources.diagnostics {
        let theme = Arc::clone(&theme);
        let body = lines.join("\n");
        let heading = theme.fg("warning", &format!("[{title}]"));
        out.push(Rc::new(std::cell::RefCell::new(ThemedText::with_padding(
            Rc::new(move || format!("{heading}\n{body}")),
            0,
            0,
        ))) as SharedComponent);
        out.push(Rc::new(std::cell::RefCell::new(Spacer::new(1))) as SharedComponent);
    }

    out
}

/// `formatCompactList`: dim, two-space indent, comma separated; sorted unless the caller says not to.
///
/// The original sorts with `localeCompare`; this sorts by bytes, which orders the ASCII paths and
/// names a listing shows the same way. A name with non-ASCII characters can order differently.
fn compact_list(items: &[String], sort: bool) -> String {
    let mut labels: Vec<String> = items
        .iter()
        .map(|item| item.trim().to_owned())
        .filter(|item| !item.is_empty())
        .collect();
    if sort {
        labels.sort();
    }
    format!("  {}", labels.join(", "))
}

/// The expanded body of a section, grouped by scope.
///
/// The original groups by `SourceInfo` (`project`, `user`, `path`) and nests package members under
/// their source. The port's resource types carry no source info, so every resource is listed under
/// one `project` heading - the visible difference is the missing `user`/package sections.
fn scope_lines(items: &[String], theme: &Theme, format_path: impl Fn(&str) -> String) -> String {
    let mut sorted: Vec<&String> = items.iter().collect();
    sorted.sort();
    let mut lines = vec![format!("  {}", theme.fg("accent", "project"))];
    for item in sorted {
        let rendered = format_path(item);
        lines.push(theme.fg("dim", &format!("    {rendered}")));
    }
    lines.join("\n")
}

fn format_display_path(path: &str, home_dir: &str, platform: PathPlatform) -> String {
    shorten_home_path(path, home_dir, platform)
}

fn format_context_path(path: &str, cwd: &str, home_dir: &str, platform: PathPlatform) -> String {
    let absolute = if std::path::Path::new(path).is_absolute() {
        path.to_owned()
    } else {
        std::path::Path::new(cwd)
            .join(path)
            .to_string_lossy()
            .into_owned()
    };
    get_cwd_relative_path(&absolute, cwd)
        .unwrap_or_else(|| format_display_path(&absolute, home_dir, platform))
}

fn format_extension_display_path(path: &str, home_dir: &str, platform: PathPlatform) -> String {
    let display = format_display_path(path, home_dir, platform);
    display
        .strip_suffix("/index.ts")
        .or_else(|| display.strip_suffix("/index.js"))
        .unwrap_or(&display)
        .to_owned()
}

/// `getCompactExtensionLabels`: the extension's last meaningful path segment, made unique.
fn compact_extension_labels(paths: &[String]) -> Vec<String> {
    let mut labels: Vec<String> = Vec::with_capacity(paths.len());
    for path in paths {
        let normalized = path.replace('\\', "/");
        let mut segments: Vec<&str> = normalized
            .split('/')
            .filter(|segment| !segment.is_empty() && *segment != "~")
            .collect();
        if segments.len() > 1 && matches!(segments.last(), Some(&"index.ts") | Some(&"index.js")) {
            segments.pop();
        }
        let mut depth = 1;
        loop {
            let take = segments.len().saturating_sub(depth);
            let candidate = segments[take..].join("/");
            let clash = labels.iter().any(|existing| existing == &candidate);
            if !clash || take == 0 {
                labels.push(candidate);
                break;
            }
            depth += 1;
        }
    }
    labels
}

/// Whether the terminal can draw the dpi logo, as the header's caller asks it.
#[must_use]
pub fn terminal_supports_logo() -> bool {
    supports_dpi_logo()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;

    fn theme() -> Arc<Theme> {
        Arc::new(default_theme().clone())
    }

    #[test]
    fn quiet_startup_hides_what_the_setting_names() {
        assert_eq!(
            startup_visibility(false, QuietStartup::False),
            StartupVisibility {
                show_header: true,
                show_details: true
            }
        );
        assert_eq!(
            startup_visibility(false, QuietStartup::Header),
            StartupVisibility {
                show_header: true,
                show_details: false
            }
        );
        assert_eq!(
            startup_visibility(false, QuietStartup::True),
            StartupVisibility {
                show_header: false,
                show_details: false
            }
        );
        // `--verbose` overrides every quiet setting, which is the original's first clause.
        assert_eq!(
            startup_visibility(true, QuietStartup::True),
            StartupVisibility {
                show_header: true,
                show_details: true
            }
        );
    }

    #[test]
    fn the_compact_header_carries_the_short_hints_and_the_onboarding_line() {
        let theme = theme();
        let text = header_text("1.2.3", &theme, false, true, false);
        assert!(text.contains("v1.2.3"), "{text}");
        assert!(text.contains("commands"), "{text}");
        assert!(text.contains("bash"), "{text}");
        assert!(
            text.contains("to show full startup help and loaded resources"),
            "{text}"
        );
        assert!(text.contains("dpi can explain its own features"), "{text}");
    }

    #[test]
    fn the_expanded_header_lists_every_hint_and_drops_the_press_line() {
        let theme = theme();
        let text = header_text("1.2.3", &theme, true, true, false);
        assert!(text.contains("to run bash (no context)"), "{text}");
        assert!(text.contains("to edit all queued messages"), "{text}");
        assert!(!text.contains("to show full startup help"), "{text}");
    }

    #[test]
    fn details_hidden_shortens_the_press_line() {
        let theme = theme();
        let text = header_text("1.2.3", &theme, false, false, false);
        assert!(text.contains("to show full startup help."), "{text}");
        assert!(!text.contains("loaded resources"), "{text}");
    }

    #[test]
    fn the_model_scope_notice_lists_models_with_their_thinking_levels() {
        let theme = theme();
        let visibility = StartupVisibility {
            show_header: true,
            show_details: true,
        };
        let notice = model_scope_notice(
            &[
                ("claude".to_owned(), Some("high".to_owned())),
                ("gpt".to_owned(), None),
            ],
            "ctrl+p",
            &theme,
            visibility,
        )
        .expect("a notice");
        assert!(notice.contains("claude:high"), "{notice}");
        assert!(notice.contains("gpt"), "{notice}");
        assert!(notice.contains("to cycle"), "{notice}");
        let hidden = StartupVisibility {
            show_header: true,
            show_details: false,
        };
        assert!(model_scope_notice(&[("m".to_owned(), None)], "", &theme, hidden).is_none());
    }

    #[test]
    fn limits_hide_a_section_that_has_no_entries() {
        let children = loaded_resource_children(
            &LoadedResources::default(),
            "/work",
            "/home/me",
            PathPlatform::Posix,
            theme(),
            false,
        );
        assert!(children.is_empty(), "no resources means no sections");
    }

    #[test]
    fn every_section_renders_with_a_spacer_after_it() {
        let resources = LoadedResources {
            context_files: vec!["/work/AGENTS.md".to_owned()],
            skills: vec!["review".to_owned()],
            prompts: vec!["plan".to_owned()],
            extensions: vec!["/work/.dpi/extensions/index.ts".to_owned()],
            diagnostics: Vec::new(),
        };
        let children = loaded_resource_children(
            &resources,
            "/work",
            "/home/me",
            PathPlatform::Posix,
            theme(),
            false,
        );
        // Context, Skills, Prompts, Extensions: each a block and a spacer, plus the context lead spacer.
        assert_eq!(
            children.len(),
            9,
            "four sections, four spacers, one lead spacer"
        );
        let first = children[1].borrow().render(80).join("\n");
        assert!(first.contains("[Context]"), "{first}");
        assert!(first.contains("AGENTS.md"), "{first}");
        let skills = children[3].borrow().render(80).join("\n");
        assert!(skills.contains("[Skills]"), "{skills}");
        assert!(skills.contains("review"), "{skills}");
        let prompts = children[5].borrow().render(80).join("\n");
        assert!(prompts.contains("[Prompts]"), "{prompts}");
        assert!(prompts.contains("/plan"), "{prompts}");
        let extensions = children[7].borrow().render(80).join("\n");
        assert!(extensions.contains("[Extensions]"), "{extensions}");
        assert!(extensions.contains("extensions"), "{extensions}");
    }

    #[test]
    fn an_extension_path_loses_its_index_file_and_stays_distinct() {
        let labels = compact_extension_labels(&[
            "/work/.dpi/extensions/index.ts".to_owned(),
            "/work/other/index.ts".to_owned(),
            "/work/other/index.js".to_owned(),
        ]);
        assert_eq!(labels[0], "extensions");
        assert_eq!(labels[1], "other");
        // The third collides with the second at every shorter suffix, so both fall back to their
        // full remaining path - the original's `getCompactNonPackageExtensionLabel` too.
        assert_eq!(labels[2], "work/other");
    }

    #[test]
    fn a_context_path_inside_the_cwd_is_relative() {
        assert_eq!(
            format_context_path(
                "/work/docs/AGENTS.md",
                "/work",
                "/home/me",
                PathPlatform::Posix
            ),
            "docs/AGENTS.md"
        );
        assert_eq!(
            format_context_path(
                "/somewhere/else/AGENTS.md",
                "/work",
                "/home/me",
                PathPlatform::Posix
            ),
            "/somewhere/else/AGENTS.md"
        );
    }
}
