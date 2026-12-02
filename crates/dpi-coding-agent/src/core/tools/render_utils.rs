// Shared rendering helpers for tool call and result rows.
//
// `render-utils.ts` is 180 lines. Most of it is pure: path shortening, line ranges, tab and carriage
// return normalisation, the collapsed and expanded argument forms, and the duration format. Three things
// are not, and the port changes them deliberately:
//
//   * `getCapabilities()` is a process-global in the original. It is a parameter here, because a library
//     that reads the environment cannot be tested without mutating it, and mutation is `unsafe` under
//     edition 2024 concurrency. The caller detects once and passes the result.
//   * `startToolTimer`/`toolTimerText` drive a `setInterval`. Rust has no ambient timer, so the state
//     records instants and the *host* ticks; the timer functions take the current time as an argument
//     instead of reading `Date.now()`.
//   * `JSON.stringify` is the crate's own `JsonValue` display, which reproduces the same text.

use dpi_ai_core::JsonValue;
use dpi_ai_core::content::{ImageContent, UserContentBlock};
use dpi_tui::terminal_image::{
    TerminalCapabilities, get_image_dimensions, hyperlink, image_fallback,
};

use crate::ansi::strip_ansi;
use crate::modes::interactive::theme::theme::Theme;
use crate::shell::sanitize_binary_output;
use crate::utils::paths::{PathInputOptions, host_path_platform, resolve_path, shorten_home_path};

/// How much of the collapsed argument preview is kept before it is cut.
const COLLAPSED_ARGS_CHARS: usize = 100;

/// `shortenHomePath` for a value that may not be a string.
///
/// The original's tools receive unvalidated arguments, so this is a trust boundary: a non-string path is
/// empty rather than an error, which is what the original does.
#[must_use]
pub fn shorten_path(path: Option<&str>) -> String {
    let Some(path) = path else {
        return String::new();
    };
    let home = std::env::var("HOME").unwrap_or_default();
    shorten_home_path(path, &home, host_path_platform())
}

/// The path as a terminal hyperlink, when the terminal supports them.
#[must_use]
pub fn link_path(
    styled_text: &str,
    raw_path: &str,
    cwd: &str,
    capabilities: &TerminalCapabilities,
) -> String {
    if !capabilities.hyperlinks {
        return styled_text.to_owned();
    }
    let absolute = resolve_path(raw_path, cwd, &PathInputOptions::default());
    hyperlink(styled_text, &file_url(&absolute))
}

/// A `file://` URL for an absolute path, matching `pathToFileURL(...).href`.
///
/// Percent-encodes what a URL forbids in a path and leaves `/` and the unreserved set alone. A space is
/// `%20`, not `+`: `pathToFileURL` uses path escaping, not query escaping.
fn file_url(absolute: &str) -> String {
    let mut url = String::from("file://");
    for character in absolute.chars() {
        match character {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '.' | '_' | '~' | '/' | ':' => {
                url.push(character)
            }
            other => {
                let mut buffer = [0u8; 4];
                for byte in other.encode_utf8(&mut buffer).as_bytes() {
                    url.push('%');
                    url.push_str(&format!("{byte:02X}"));
                }
            }
        }
    }
    url
}

/// The value as a display string, or `None` when it is neither a string nor absent.
///
/// `null` displays as empty; a number or object does not display at all. That asymmetry is the original's:
/// a missing argument is normal, a wrongly-typed one is a bug the renderer flags.
#[must_use]
pub fn str(value: Option<&JsonValue>) -> Option<String> {
    match value {
        None | Some(JsonValue::Null) => Some(String::new()),
        Some(JsonValue::String(text)) => Some(text.clone()),
        Some(_) => None,
    }
}

/// A finite number or a numeric string.
fn parse_line_number(value: Option<&JsonValue>) -> Option<i64> {
    match value? {
        JsonValue::Number(number) => {
            let float = number.get();
            // A line offset is an integer; a finite fractional one truncates, as `Number.isFinite`
            // followed by arithmetic does in the original.
            float.is_finite().then_some(float as i64)
        }
        JsonValue::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(integer) = trimmed.parse::<i64>() {
                return Some(integer);
            }
            trimmed
                .parse::<f64>()
                .ok()
                .filter(|float| float.is_finite())
                .map(|float| float as i64)
        }
        _ => None,
    }
}

/// A read call's line range, such as `:10-19`, or empty when the range is malformed.
///
/// An omitted `offset` starts at 1, and an omitted `limit` gives `:10` alone. A range whose computed end is
/// zero gets no `-end` suffix, matching the original's `end ? ... : ""` check.
#[must_use]
pub fn format_read_line_range(offset: Option<&JsonValue>, limit: Option<&JsonValue>) -> String {
    // Strict schemas represent an omitted optional argument as `null`.
    let absent =
        |value: Option<&JsonValue>| value.is_none_or(|value| matches!(value, JsonValue::Null));
    if absent(offset) && absent(limit) {
        return String::new();
    }
    let start = if absent(offset) {
        1
    } else {
        match parse_line_number(offset) {
            Some(number) => number,
            None => return String::new(),
        }
    };
    if absent(limit) {
        return format!(":{start}");
    }
    let Some(count) = parse_line_number(limit) else {
        return String::new();
    };
    let end = start + count - 1;
    if end == 0 {
        format!(":{start}")
    } else {
        format!(":{start}-{end}")
    }
}

/// Tabs become three spaces, which is the original's `\t` replacement.
#[must_use]
pub fn replace_tabs(text: &str) -> String {
    text.replace('\t', "   ")
}

/// Carriage returns are dropped, so a progress line does not overwrite the row.
#[must_use]
pub fn normalize_display_text(text: &str) -> String {
    text.replace('\r', "")
}

/// A tool result's text, with image blocks replaced by their indicator when they will not be shown.
///
/// A text block is unwrapped of ANSI and of control characters: a tool result is display text, and a
/// command that emits escape sequences must not paint the transcript.
#[must_use]
pub fn get_text_output(
    content: &[UserContentBlock],
    show_images: bool,
    capabilities: &TerminalCapabilities,
) -> String {
    let text = content
        .iter()
        .filter_map(|block| match block {
            UserContentBlock::Text(text) => Some(text.text.clone()),
            UserContentBlock::Image(_) => None,
        })
        .map(|text| normalize_display_text(&sanitize_binary_output(&strip_ansi(&text))))
        .collect::<Vec<_>>()
        .join("\n");

    let images: Vec<&ImageContent> = content
        .iter()
        .filter_map(|block| match block {
            UserContentBlock::Image(image) => Some(image),
            UserContentBlock::Text(_) => None,
        })
        .collect();
    // The image is only shown when the terminal can show it and the caller asked; else an indicator.
    if images.is_empty() || (capabilities.images.is_some() && show_images) {
        return text;
    }
    let indicators = images
        .iter()
        .map(|image| {
            let dimensions = if image.data.is_empty() || image.mime_type.is_empty() {
                None
            } else {
                get_image_dimensions(&image.data, &image.mime_type)
            };
            image_fallback(&image.mime_type, dimensions, None)
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        indicators
    } else {
        format!("{text}\n{indicators}")
    }
}

/// The generic tool call header: the title with its arguments.
///
/// Collapsed, the arguments are `key=value` pairs on the title line, cut to a fixed width. Expanded, each
/// is its own `key: value` line below the title, where a string is shown raw (so a multi-line value reads
/// as a block) and every other value is JSON. The continuation indent is what makes an expanded value
/// readable under its key.
#[must_use]
pub fn format_tool_call_with_args(
    title: &str,
    args: Option<&JsonValue>,
    theme: &'static Theme,
    expanded: bool,
) -> String {
    let header = theme.fg("toolTitle", &theme.bold(title));
    let Some(args) = args.filter(|args| !matches!(args, JsonValue::Null)) else {
        return header;
    };
    let entries: Vec<(&str, &JsonValue)> = match args {
        JsonValue::Object(object) => object.iter().collect(),
        other => vec![("args", other)],
    };
    if entries.is_empty() {
        return header;
    }
    if expanded {
        let lines = entries
            .iter()
            .map(|(key, value)| {
                // A string renders as its contents; everything else as its JSON text, which is what the
                // original's `typeof value === "string"` branch produces.
                let text = match value {
                    JsonValue::String(text) => text.clone(),
                    other => other.to_json_text(),
                };
                format!(
                    "  {key}: {}",
                    replace_tabs(&text)
                        .replace('\r', "")
                        .split('\n')
                        .collect::<Vec<_>>()
                        .join("\n    ")
                )
            })
            .collect::<Vec<_>>();
        return format!("{header}\n{}", theme.fg("muted", &lines.join("\n")));
    }
    let pairs = entries
        .iter()
        .map(|(key, value)| format!("{key}={}", value.to_json_text()))
        .collect::<Vec<_>>()
        .join(" ");
    let preview = if pairs.chars().count() > COLLAPSED_ARGS_CHARS {
        format!(
            "{}...",
            pairs
                .chars()
                .take(COLLAPSED_ARGS_CHARS.saturating_sub(3))
                .collect::<String>()
        )
    } else {
        pairs
    };
    format!("{header} {}", theme.fg("muted", &preview))
}

/// A duration as `4.2s` below a minute, then `1m 30s`, then `2h 3m 4s`.
#[must_use]
pub fn format_tool_duration(ms: u64) -> String {
    let seconds = ms as f64 / 1000.0;
    if seconds < 60.0 {
        return format!("{seconds:.1}s");
    }
    let total_seconds = seconds as u64;
    let minutes = total_seconds / 60;
    let remainder = total_seconds % 60;
    if minutes < 60 {
        return format!("{minutes}m {remainder}s");
    }
    format!("{}h {}m {remainder}s", minutes / 60, minutes % 60)
}

/// The renderer's timing state for one tool row.
///
/// The host advances `ended_at`; this records what it is told. `interval_running` is what the original's
/// `setInterval` handle means, so the host knows whether a tick is expected.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ToolTimerState {
    /// When execution started, in milliseconds since the epoch.
    pub started_at: Option<u64>,
    /// When the result became final.
    pub ended_at: Option<u64>,
    /// Whether the host is expected to tick this row.
    pub interval_running: bool,
}

impl ToolTimerState {
    /// Records the start, once per execution.
    ///
    /// A second call for the same execution is ignored, which is what keeps the elapsed time from
    /// resetting on every frame.
    pub fn start(&mut self, execution_started: bool, now_ms: u64) {
        if execution_started && self.started_at.is_none() {
            self.started_at = Some(now_ms);
            self.ended_at = None;
        }
    }
}

/// The row's timing line, or `None` when it has nothing to report.
///
/// `Elapsed` while the result is partial and still running, `Took` once it is final. A final result's
/// recorded duration wins over the renderer's own clock, because the recorded one survives a reload.
#[must_use]
pub fn tool_timer_text(
    state: &mut ToolTimerState,
    is_partial: bool,
    is_error: bool,
    duration_ms: Option<u64>,
    now_ms: u64,
) -> Option<String> {
    if state.started_at.is_some() && is_partial {
        state.interval_running = true;
    }
    if !is_partial || is_error {
        if state.ended_at.is_none() {
            state.ended_at = Some(now_ms);
        }
        state.interval_running = false;
    }
    if !is_partial {
        if let Some(duration) = duration_ms {
            return Some(format!("Took {}", format_tool_duration(duration)));
        }
    }
    let started = state.started_at?;
    let end = state.ended_at.unwrap_or(now_ms);
    let label = if is_partial { "Elapsed" } else { "Took" };
    Some(format!(
        "{label} {}",
        format_tool_duration(end.saturating_sub(started))
    ))
}

/// The marker for an argument that failed validation.
#[must_use]
pub fn invalid_arg_text(theme: &'static Theme) -> String {
    theme.fg("error", "[invalid arg]")
}

/// A tool's path argument, shortened and linked.
///
/// `None` means the argument was the wrong type; an empty string means it was absent, which falls back to
/// the caller's placeholder or to an ellipsis.
#[must_use]
pub fn render_tool_path(
    raw_path: Option<&str>,
    theme: &'static Theme,
    cwd: &str,
    capabilities: &TerminalCapabilities,
    empty_fallback: Option<&str>,
) -> String {
    if raw_path.is_none() {
        return invalid_arg_text(theme);
    }
    let value = raw_path
        .filter(|value| !value.is_empty())
        .or(empty_fallback);
    match value {
        None | Some("") => theme.fg("toolOutput", "..."),
        Some(value) => link_path(
            &theme.fg("accent", &shorten_path(Some(value))),
            value,
            cwd,
            capabilities,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;

    fn number(value: i64) -> JsonValue {
        JsonValue::Number(dpi_ai_core::JsNumber::from(value))
    }

    fn object(entries: &[(&str, JsonValue)]) -> JsonValue {
        let mut map = dpi_ai_core::JsonObject::default();
        for (key, value) in entries {
            map.insert((*key).to_owned(), value.clone());
        }
        JsonValue::Object(map)
    }

    #[test]
    fn a_line_range_defaults_its_start_and_omits_an_absent_limit() {
        assert_eq!(format_read_line_range(None, None), "");
        assert_eq!(format_read_line_range(Some(&number(10)), None), ":10");
        assert_eq!(
            format_read_line_range(Some(&number(10)), Some(&number(10))),
            ":10-19"
        );
    }

    #[test]
    fn a_numeric_string_is_a_valid_line_number() {
        let offset = JsonValue::String("10".into());
        let limit = JsonValue::String("5".into());
        assert_eq!(
            format_read_line_range(Some(&offset), Some(&limit)),
            ":10-14"
        );
    }

    #[test]
    fn a_malformed_range_is_empty_rather_than_wrong() {
        // A schema-validated read can still be handed a non-numeric offset by a model that guessed.
        let offset = JsonValue::String("abc".into());
        assert_eq!(format_read_line_range(Some(&offset), None), "");
        let object_value = object(&[]);
        assert_eq!(format_read_line_range(Some(&object_value), None), "");
    }

    #[test]
    fn a_zero_range_reproduces_the_originals_double_dash() {
        // Verified by running the real `render-utils.ts`: `offset=0, limit=0` gives `":0--1"`, because the
        // suffix is emitted whenever the computed end is truthy - and `-1` is. Only an end of exactly zero
        // suppresses it, which is why `offset=0, limit=1` gives `":0"`.
        assert_eq!(
            format_read_line_range(Some(&number(0)), Some(&number(0))),
            ":0--1"
        );
        assert_eq!(
            format_read_line_range(Some(&number(0)), Some(&number(1))),
            ":0"
        );
    }

    #[test]
    fn durations_switch_form_at_a_minute_and_an_hour() {
        assert_eq!(format_tool_duration(4_200), "4.2s");
        assert_eq!(format_tool_duration(59_900), "59.9s");
        assert_eq!(format_tool_duration(60_000), "1m 0s");
        assert_eq!(format_tool_duration(90_000), "1m 30s");
        assert_eq!(format_tool_duration(3_600_000), "1h 0m 0s");
        assert_eq!(format_tool_duration(3_784_000), "1h 3m 4s");
    }

    #[test]
    fn collapsed_arguments_are_cut_and_suffixed() {
        let long = "x".repeat(200);
        let args = object(&[("path", JsonValue::String(long))]);
        let rendered = format_tool_call_with_args("read", Some(&args), default_theme(), false);
        assert!(
            rendered.contains("..."),
            "a cut preview ends in an ellipsis"
        );
        assert!(
            !rendered.contains(&"x".repeat(200)),
            "the whole value is not shown"
        );
    }

    #[test]
    fn a_short_collapsed_preview_is_not_cut() {
        let args = object(&[("path", JsonValue::String("a.txt".into()))]);
        let rendered = format_tool_call_with_args("read", Some(&args), default_theme(), false);
        assert!(rendered.contains("path=\"a.txt\""), "got {rendered:?}");
        assert!(!rendered.contains("..."));
    }

    #[test]
    fn expanded_arguments_indent_continuation_lines() {
        let args = object(&[("command", JsonValue::String("one\ntwo".into()))]);
        let rendered = format_tool_call_with_args("bash", Some(&args), default_theme(), true);
        assert!(rendered.contains("  command: one"), "got {rendered:?}");
        assert!(rendered.contains("    two"), "the second line is indented");
    }

    #[test]
    fn a_non_object_argument_becomes_one_args_entry() {
        let args = JsonValue::String("plain".into());
        let rendered = format_tool_call_with_args("tool", Some(&args), default_theme(), false);
        assert!(rendered.contains("args=\"plain\""), "got {rendered:?}");
    }

    #[test]
    fn a_null_argument_leaves_the_title_alone() {
        let rendered =
            format_tool_call_with_args("tool", Some(&JsonValue::Null), default_theme(), false);
        assert!(!rendered.contains('='), "got {rendered:?}");
    }

    #[test]
    fn a_timer_reports_elapsed_then_took() {
        let mut state = ToolTimerState::default();
        state.start(true, 1_000);
        assert_eq!(
            tool_timer_text(&mut state, true, false, None, 5_200).as_deref(),
            Some("Elapsed 4.2s")
        );
        assert_eq!(
            tool_timer_text(&mut state, false, false, None, 5_200).as_deref(),
            Some("Took 4.2s")
        );
    }

    #[test]
    fn a_recorded_duration_wins_over_the_clock() {
        // A result reloaded from a session has its own duration, which is monotonic.
        let mut state = ToolTimerState::default();
        state.start(true, 1_000);
        assert_eq!(
            tool_timer_text(&mut state, false, false, Some(9_900), 5_200).as_deref(),
            Some("Took 9.9s")
        );
    }

    #[test]
    fn a_row_with_no_start_time_reports_nothing() {
        let mut state = ToolTimerState::default();
        assert_eq!(tool_timer_text(&mut state, true, false, None, 1_000), None);
    }

    #[test]
    fn an_error_stops_the_ticking_but_keeps_the_elapsed_label() {
        // Verified against the real `render-utils.ts`: an error ends the clock but the label still follows
        // `isPartial`, so a partial error reads `Elapsed`, not `Took`.
        let mut state = ToolTimerState::default();
        state.start(true, 1_000);
        assert_eq!(
            tool_timer_text(&mut state, true, true, None, 2_000).as_deref(),
            Some("Elapsed 1.0s")
        );
        assert!(!state.interval_running, "an error stops the ticking");
        assert_eq!(state.ended_at, Some(2_000), "the end is recorded once");
    }

    #[test]
    fn a_start_is_recorded_once() {
        let mut state = ToolTimerState::default();
        state.start(true, 1_000);
        state.start(true, 9_000);
        assert_eq!(state.started_at, Some(1_000), "the first start wins");
    }

    #[test]
    fn a_file_url_escapes_what_a_url_forbids() {
        assert_eq!(file_url("/tmp/a b.txt"), "file:///tmp/a%20b.txt");
        assert_eq!(file_url("/tmp/plain.txt"), "file:///tmp/plain.txt");
    }

    #[test]
    fn hyperlinks_are_absent_when_the_terminal_lacks_them() {
        let capabilities = TerminalCapabilities {
            images: None,
            true_color: false,
            hyperlinks: false,
        };
        assert_eq!(link_path("text", "/tmp/x", "/tmp", &capabilities), "text");
    }

    #[test]
    fn a_wrong_typed_path_is_flagged_rather_than_shown() {
        let capabilities = TerminalCapabilities {
            images: None,
            true_color: false,
            hyperlinks: false,
        };
        let rendered = render_tool_path(None, default_theme(), "/tmp", &capabilities, None);
        assert!(rendered.contains("[invalid arg]"), "got {rendered:?}");
        let empty = render_tool_path(Some(""), default_theme(), "/tmp", &capabilities, None);
        assert!(empty.contains("..."), "got {empty:?}");
    }
}
