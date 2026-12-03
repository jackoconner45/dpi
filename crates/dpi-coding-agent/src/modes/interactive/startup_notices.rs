// The startup notices: the changelog block, the "Update Available" box and the "Package Updates
// Available" box.
//
// `interactive-mode.ts` spreads these over three places - `getChangelogForDisplay` /
// `showStartupNoticesIfNeeded` for the changelog, `showNewVersionNotification` for dpi itself and
// `showPackageUpdateNotification` for the installed packages - but they share one shape: a
// `DynamicBorder`, a `ThemedText` whose built string carries the colours, and a closing border. This
// module keeps that shape, and keeps the two decisions (which changelog entries are new, which
// notices to draw) apart from the drawing so a test can check them without a terminal.
//
// The textual half of each notice is a plain `String` builder: the original builds one interpolated
// string per notice, and asserting on `strip_ansi(version_notice_text(..))` is what makes "matches
// the original's exact text" a check rather than a claim.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use dpi_tui::component::SharedComponent;
use dpi_tui::components::basic::{Spacer, Styler, Text};
use dpi_tui::components::markdown::{DefaultTextStyle, Markdown, MarkdownOptions};
use dpi_tui::terminal_image::hyperlink;

use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::{Theme, markdown_theme_arc};
use crate::utils::changelog::{ChangelogEntry, get_new_entries, normalize_changelog_links};
use crate::utils::version_check::LatestDpiRelease;

/// The changelog address the update box points at: this repository's changelog.
pub const CHANGELOG_URL: &str =
    "https://github.com/jackoconner45/dpi/blob/main/crates/dpi-coding-agent/CHANGELOG.md";

/// What `getChangelogForDisplay` decided for this run.
///
/// `record` is the `lastChangelogVersion` the original writes; it is set on a fresh install, on an
/// unreadable stored version, and after showing entries - never when the session is resumed or when
/// there is nothing new, which is exactly the original's three branches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangelogDecision {
    /// The version to store, when one is stored.
    pub record: Option<String>,
    /// The markdown to show, when entries are new.
    pub markdown: Option<String>,
}

/// `getChangelogForDisplay`: the entries a starting version has not seen.
///
/// A resumed session never shows the changelog (its transcript already has messages), and the
/// stored version is not touched in that case either - the original returns before the settings
/// manager is asked.
#[must_use]
pub fn changelog_decision(
    entries: &[ChangelogEntry],
    last_version: Option<&str>,
    current_version: &str,
    resumed: bool,
) -> ChangelogDecision {
    if resumed {
        return ChangelogDecision::default();
    }
    let Some(last_version) = last_version.filter(|version| !version.is_empty()) else {
        // Fresh install: record the version and show nothing.
        return ChangelogDecision {
            record: Some(current_version.to_owned()),
            markdown: None,
        };
    };
    let Some(new_entries) = get_new_entries(entries, last_version) else {
        // Unreadable stored version: record the current one so a later update compares again.
        return ChangelogDecision {
            record: Some(current_version.to_owned()),
            markdown: None,
        };
    };
    if new_entries.is_empty() {
        return ChangelogDecision::default();
    }
    let markdown = new_entries
        .iter()
        .map(|entry| normalize_changelog_links(&entry.content, &entry.version()))
        .collect::<Vec<_>>()
        .join("\n\n");
    ChangelogDecision {
        record: Some(current_version.to_owned()),
        markdown: Some(markdown),
    }
}

/// The changelog block `showStartupNoticesIfNeeded` adds: a spacer, a plain border, the
/// "What's New" heading, the entries, a spacer and the closing border.
#[must_use]
pub fn changelog_components(markdown: &str, theme: &Arc<Theme>) -> Vec<SharedComponent> {
    vec![
        spacer(1),
        border(theme, "border"),
        text(theme.bold(&theme.fg("accent", "What's New")), 1, 0),
        // `showStartupNoticesIfNeeded` puts a spacer between the heading and the entries.
        spacer(1),
        markdown_block(markdown.trim(), 1, 0, theme, None),
        spacer(1),
        border(theme, "border"),
    ]
}

/// The box's first two lines, shared by the text builder and the component tree so the two cannot
/// drift: the heading, then the version and the command that updates it.
fn version_heading(release: &LatestDpiRelease, theme: &Theme, app_name: &str) -> String {
    let heading = theme.bold(&theme.fg("warning", "Update Available"));
    let instruction = format!(
        "{}{}",
        theme.fg(
            "muted",
            &format!("New version {} is available. Run ", release.version)
        ),
        theme.fg("accent", &format!("{app_name} update"))
    );
    format!("{heading}\n{instruction}")
}

/// `showNewVersionNotification`'s body: the heading and instruction, an optional release note in
/// muted markdown, then the changelog line.
#[must_use]
pub fn version_notice_text(
    release: &LatestDpiRelease,
    hyperlinks: bool,
    theme: &Theme,
    app_name: &str,
) -> String {
    let mut body = version_heading(release, theme, app_name);
    if let Some(note) = release
        .note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty())
    {
        body.push_str("\n\n");
        body.push_str(&theme.fg("muted", note));
    }
    body.push('\n');
    body.push_str(&changelog_line(hyperlinks, theme));
    body
}

/// The update box: a warning-coloured border around [`version_notice_text`].
#[must_use]
pub fn version_notice_components(
    release: &LatestDpiRelease,
    hyperlinks: bool,
    theme: &Arc<Theme>,
    app_name: &str,
) -> Vec<SharedComponent> {
    let mut children = vec![spacer(1), border(theme, "warning")];
    children.push(text(version_heading(release, theme, app_name), 1, 0));
    if let Some(note) = release
        .note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty())
    {
        // The release note is changelog markdown painted in the muted token, with its own spacers.
        children.push(spacer(1));
        children.push(markdown_block(note, 1, 0, theme, Some(muted_style(theme))));
        children.push(spacer(1));
    }
    children.push(text(changelog_line(hyperlinks, theme), 1, 0));
    children.push(border(theme, "warning"));
    children
}

/// `showPackageUpdateNotification`'s body: the heading, the instruction, and one `- <name>` line per
/// package.
#[must_use]
pub fn package_notice_text(packages: &[String], theme: &Theme, app_name: &str) -> String {
    let heading = theme.bold(&theme.fg("warning", "Package Updates Available"));
    let instruction = format!(
        "{}{}",
        theme.fg("muted", "Package updates are available. Run "),
        theme.fg("accent", &format!("{app_name} update --extensions"))
    );
    let names = packages
        .iter()
        .map(|package| format!("- {package}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{heading}\n{instruction}\n{}\n{names}",
        theme.fg("muted", "Packages:")
    )
}

/// The package box: a warning-coloured border around [`package_notice_text`].
#[must_use]
pub fn package_notice_components(
    packages: &[String],
    theme: &Arc<Theme>,
    app_name: &str,
) -> Vec<SharedComponent> {
    vec![
        spacer(1),
        border(theme, "warning"),
        text(package_notice_text(packages, theme, app_name), 1, 0),
        border(theme, "warning"),
    ]
}

/// `Changelog: <url>`, with the URL hyperlinked when the terminal supports it.
fn changelog_line(hyperlinks: bool, theme: &Theme) -> String {
    let url = if hyperlinks {
        hyperlink(&theme.fg("accent", CHANGELOG_URL), CHANGELOG_URL)
    } else {
        theme.fg("accent", CHANGELOG_URL)
    };
    format!("{}{url}", theme.fg("muted", "Changelog: "))
}

/// The note's default text style: the muted token over every token that has no colour of its own.
fn muted_style(theme: &Arc<Theme>) -> DefaultTextStyle {
    let theme = Arc::clone(theme);
    DefaultTextStyle {
        color: Some(Rc::new(move |text: &str| theme.fg("muted", text))),
        bg_color: None,
        bold: false,
        italic: false,
        strikethrough: false,
        underline: false,
    }
}

fn markdown_block(
    markdown: &str,
    padding_x: usize,
    padding_y: usize,
    theme: &Arc<Theme>,
    style: Option<DefaultTextStyle>,
) -> SharedComponent {
    Rc::new(RefCell::new(Markdown::new(
        markdown,
        padding_x,
        padding_y,
        markdown_theme_arc(Arc::clone(theme)),
        style,
        MarkdownOptions::default(),
    ))) as SharedComponent
}

fn border(theme: &Arc<Theme>, token: &'static str) -> SharedComponent {
    let theme = Arc::clone(theme);
    let styler: Styler = Rc::new(move |text: &str| theme.fg(token, text));
    Rc::new(RefCell::new(DynamicBorder::with_style(styler))) as SharedComponent
}

fn spacer(lines: usize) -> SharedComponent {
    Rc::new(RefCell::new(Spacer::new(lines))) as SharedComponent
}

fn text(value: String, padding_x: usize, padding_y: usize) -> SharedComponent {
    Rc::new(RefCell::new(Text::new(value, padding_x, padding_y, None))) as SharedComponent
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::strip_ansi;
    use crate::modes::interactive::theme::theme::default_theme;
    use crate::utils::changelog::parse_changelog_text;

    fn theme() -> Arc<Theme> {
        Arc::new(default_theme().clone())
    }

    fn release(version: &str, note: Option<&str>) -> LatestDpiRelease {
        LatestDpiRelease {
            version: version.to_owned(),
            package_name: None,
            note: note.map(str::to_owned),
        }
    }

    #[test]
    fn the_shipped_changelog_parses_and_has_entries_older_than_the_current_version() {
        let path = crate::utils::changelog::changelog_path().expect("the bundled changelog");
        let entries = crate::utils::changelog::parse_changelog(&path);
        assert!(!entries.is_empty(), "{} parsed no entries", path.display());
        let decision = changelog_decision(&entries, Some("1.0.1"), "1.6.1", false);
        assert!(
            decision.markdown.is_some(),
            "1.6.1's changelog has entries newer than 1.0.1"
        );
    }

    #[test]
    fn a_fresh_install_records_the_version_and_shows_nothing() {
        let entries = parse_changelog_text("## 1.6.1\nnotes");
        let decision = changelog_decision(&entries, None, "1.6.1", false);
        assert_eq!(decision.record.as_deref(), Some("1.6.1"));
        assert_eq!(decision.markdown, None);
    }

    #[test]
    fn only_entries_newer_than_the_stored_version_are_shown() {
        let entries = parse_changelog_text("## 1.6.1\nnew\n## 1.6.0\nolder\n## 1.0.1\nseen");
        let decision = changelog_decision(&entries, Some("1.6.0"), "1.6.1", false);
        assert_eq!(decision.record.as_deref(), Some("1.6.1"));
        let markdown = decision.markdown.expect("new entries");
        assert!(markdown.contains("## 1.6.1"));
        assert!(!markdown.contains("## 1.6.0"));
        assert!(!markdown.contains("## 1.0.1"));
    }

    #[test]
    fn nothing_new_shows_nothing_and_does_not_rewrite_the_setting() {
        let entries = parse_changelog_text("## 1.6.1\nnotes");
        let decision = changelog_decision(&entries, Some("1.6.1"), "1.6.1", false);
        assert_eq!(decision, ChangelogDecision::default());
    }

    #[test]
    fn an_unreadable_stored_version_is_replaced_without_showing_anything() {
        let entries = parse_changelog_text("## 1.6.1\nnotes");
        let decision = changelog_decision(&entries, Some("nonsense"), "1.6.1", false);
        assert_eq!(decision.record.as_deref(), Some("1.6.1"));
        assert_eq!(decision.markdown, None);
    }

    #[test]
    fn a_resumed_session_shows_nothing_and_leaves_the_setting_alone() {
        let entries = parse_changelog_text("## 1.6.1\nnotes");
        let decision = changelog_decision(&entries, Some("1.0.1"), "1.6.1", true);
        assert_eq!(decision, ChangelogDecision::default());
    }

    #[test]
    fn the_changelog_block_is_a_bordered_whats_new_heading() {
        let components = changelog_components("## 1.6.1\n- a note", &theme());
        let lines: Vec<String> = components
            .iter()
            .flat_map(|component| component.borrow().render(40))
            .map(|line| strip_ansi(&line))
            .collect();
        assert!(lines.iter().any(|line| line.trim() == "What's New"));
        // A spacer, the border, the heading, a spacer, the markdown, a spacer and the closing border.
        assert_eq!(components.len(), 7);
        assert!(lines[0].is_empty());
        assert_eq!(lines[1], "─".repeat(40));
        assert_eq!(
            lines.last().map(String::as_str),
            Some("─".repeat(40).as_str())
        );
    }

    #[test]
    fn the_changelog_block_renders_border_heading_spacer_markdown_spacer_border() {
        let components = changelog_components("## 1.6.1\n- a note", &theme());
        let rendered: Vec<String> = components
            .iter()
            .flat_map(|component| component.borrow().render(30))
            .map(|line| strip_ansi(&line))
            .collect();
        assert!(rendered[0].is_empty(), "a spacer opens the block");
        assert_eq!(rendered[1], "─".repeat(30), "the top border");
        assert_eq!(rendered[2].trim(), "What's New", "the heading");
        assert!(rendered[3].is_empty(), "a spacer before the entries");
        assert!(
            rendered[4..].iter().any(|line| line.contains("a note")),
            "the entries between the spacers"
        );
        let last = rendered.last().expect("a closing border");
        assert_eq!(last, &"─".repeat(30));
        let before_last = &rendered[rendered.len() - 2];
        assert!(before_last.is_empty(), "the spacer after the entries");
    }

    #[test]
    fn the_version_notice_ends_with_the_changelog_line_and_a_border() {
        let components = version_notice_components(&release("1.7.0", None), false, &theme(), "dpi");
        let rendered: Vec<String> = components
            .iter()
            .flat_map(|component| component.borrow().render(60))
            .map(|line| strip_ansi(&line))
            .collect();
        let changelog_index = rendered
            .iter()
            .position(|line| line.contains("Changelog: https://github.com/jackoconner45/dpi"))
            .expect("the changelog line");
        assert_eq!(changelog_index, rendered.len() - 2);
        assert_eq!(rendered[rendered.len() - 1], "─".repeat(60));
        assert!(rendered[0].is_empty(), "a spacer precedes the box");
        assert_eq!(rendered[1], "─".repeat(60), "the warning border opens it");
    }

    #[test]
    fn the_package_notice_box_has_no_note_spacers() {
        let components = package_notice_components(&["a".to_owned()], &theme(), "dpi");
        let rendered: Vec<String> = components
            .iter()
            .flat_map(|component| component.borrow().render(40))
            .map(|line| strip_ansi(&line))
            .collect();
        // spacer, border, the five text lines, border - no blank line inside the box.
        assert_eq!(rendered.len(), 2 + 5 + 1);
        assert!(
            rendered[3..rendered.len() - 1]
                .iter()
                .all(|line| !line.trim().is_empty())
        );
    }

    #[test]
    fn the_version_notice_text_is_the_originals_three_lines() {
        let body = strip_ansi(&version_notice_text(
            &release("1.7.0", None),
            false,
            &theme(),
            "dpi",
        ));
        assert_eq!(
            body,
            "Update Available\nNew version 1.7.0 is available. Run dpi update\nChangelog: https://github.com/jackoconner45/dpi/blob/main/crates/dpi-coding-agent/CHANGELOG.md"
        );
    }

    #[test]
    fn the_changelog_line_is_hyperlinked_only_when_the_terminal_supports_it() {
        let plain = version_notice_text(&release("1.7.0", None), false, &theme(), "dpi");
        assert!(!plain.contains("\u{1b}]8;;"));
        let linked = version_notice_text(&release("1.7.0", None), true, &theme(), "dpi");
        assert!(linked.contains("\u{1b}]8;;https://github.com/jackoconner45/dpi"));
    }

    #[test]
    fn a_release_note_is_rendered_as_muted_markdown_between_spacers() {
        let components = version_notice_components(
            &release("1.7.0", Some("### Fixed\n- a crash")),
            false,
            &theme(),
            "dpi",
        );
        // spacer, top border, heading+instruction, spacer, note, spacer, changelog line, border
        assert_eq!(components.len(), 8);
        let rendered: Vec<String> = components
            .iter()
            .flat_map(|component| component.borrow().render(60))
            .map(|line| strip_ansi(&line))
            .collect();
        let joined = rendered.join("\n");
        assert!(joined.contains("Fixed"));
        assert!(joined.contains("- a crash"));
    }

    #[test]
    fn the_package_notice_lists_one_dash_line_per_package() {
        let packages = vec![
            "pi-subagents".to_owned(),
            "@narumitw/pi-usage".to_owned(),
            "pi-goal-x".to_owned(),
        ];
        let body = strip_ansi(&package_notice_text(&packages, &theme(), "dpi"));
        assert_eq!(
            body,
            "Package Updates Available\nPackage updates are available. Run dpi update --extensions\nPackages:\n- pi-subagents\n- @narumitw/pi-usage\n- pi-goal-x"
        );
    }

    #[test]
    fn the_package_box_is_a_warning_border_a_text_and_a_closing_border() {
        let components = package_notice_components(&["pi-subagents".to_owned()], &theme(), "dpi");
        assert_eq!(components.len(), 4);
        let rendered: Vec<String> = components
            .iter()
            .flat_map(|component| component.borrow().render(50))
            .map(|line| strip_ansi(&line))
            .collect();
        assert_eq!(rendered[1], "─".repeat(50));
        assert_eq!(
            rendered.last().map(String::as_str),
            Some("─".repeat(50).as_str())
        );
    }
}
