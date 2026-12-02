// Differential tests for the interactive components against the original library.
//
// Every expectation in `fixtures/components.json` was produced by the TypeScript components in
// packages/tui/src (see tools/suites/components.mjs), including the SGR styling: the painters below
// build the same sequences the suite passes as theme functions.

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::alt_screen_flash::AltScreenFlash;
use dpi_tui::components::cancellable_loader::CancellableLoader;
use dpi_tui::components::input::{Input, InputOptions};
use dpi_tui::components::loader::{Loader, LoaderIndicator};
use dpi_tui::components::scroll_view::{
    ScrollFollow, ScrollOverscroll, ScrollToOptions, ScrollView, ScrollViewOptions,
    ScrollViewScrollbar,
};
use dpi_tui::components::select_list::{
    SelectItem, SelectList, SelectListLayoutOptions, SelectListTheme, TruncatePrimaryContext,
};
use dpi_tui::components::settings_list::{
    SettingItem, SettingsList, SettingsListOptions, SettingsListTheme,
};
use serde_json::Value;
use std::cell::RefCell;
use std::rc::Rc;

fn fixture() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/components.json"
    );
    let text = std::fs::read_to_string(path).expect("read components.json");
    serde_json::from_str(&text).expect("parse components.json")
}

/// The suite's `paint(open, close)`.
fn paint(open: &'static str, close: &'static str) -> Rc<dyn Fn(&str) -> String> {
    Rc::new(move |text: &str| format!("\x1b[{open}m{text}\x1b[{close}m"))
}

fn identity() -> Rc<dyn Fn(&str) -> String> {
    Rc::new(|text| text.to_string())
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("array")
        .iter()
        .map(|item| item.as_str().expect("string").to_string())
        .collect()
}

fn widths(case: &Value) -> Vec<usize> {
    case["widths"]
        .as_array()
        .expect("widths")
        .iter()
        .map(|width| width.as_u64().expect("width") as usize)
        .collect()
}

fn inputs(case: &Value) -> Vec<String> {
    strings(&case["inputs"])
}

fn optional_strings(value: &Value) -> Option<Vec<String>> {
    value.as_array().map(|_| strings(value))
}

/// Compare one case's expected renders with the actual ones.
fn compare(
    component: &str,
    index: usize,
    expected: &[Vec<String>],
    actual: Vec<Vec<String>>,
    mismatches: &mut Vec<String>,
) {
    if expected.len() != actual.len() {
        mismatches.push(format!(
            "{component}[{index}]: expected {} renders, got {}",
            expected.len(),
            actual.len()
        ));
        return;
    }
    for (render_index, (expected_lines, actual_lines)) in
        expected.iter().zip(actual.iter()).enumerate()
    {
        if expected_lines == actual_lines {
            continue;
        }
        mismatches.push(format!(
            "{component}[{index}] render {render_index}:\n  expected {expected_lines:?}\n  actual   {actual_lines:?}"
        ));
    }
}

#[test]
fn input_matches_oracle() {
    let data = fixture();
    let cases = data["input"].as_array().expect("input");
    let mut mismatches = Vec::new();

    for (index, case) in cases.iter().enumerate() {
        let options = InputOptions {
            prompt: case["prompt"].as_str().unwrap_or("> ").to_string(),
            placeholder: case["placeholder"].as_str().unwrap_or("").to_string(),
            placeholder_style: identity(),
        };
        let mut input = Input::new(options);
        input.set_focused(case["focused"].as_bool().expect("focused"));
        for data in inputs(case) {
            input.handle_input(&data);
        }
        let actual: Vec<Vec<String>> = widths(case)
            .into_iter()
            .map(|width| input.render(width))
            .collect();
        let expected: Vec<Vec<String>> = case["renders"]
            .as_array()
            .expect("renders")
            .iter()
            .map(strings)
            .collect();
        compare("input", index, &expected, actual, &mut mismatches);
    }

    assert!(
        mismatches.is_empty(),
        "input: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn select_list_matches_oracle() {
    let data = fixture();
    let cases = data["selectList"].as_array().expect("selectList");
    let mut mismatches = Vec::new();

    for (index, case) in cases.iter().enumerate() {
        let items: Vec<SelectItem> = case["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| SelectItem {
                value: item["value"].as_str().expect("value").to_string(),
                label: item["label"].as_str().expect("label").to_string(),
                description: item["description"].as_str().map(str::to_string),
            })
            .collect();

        let layout_value = &case["layout"];
        let truncate_primary = layout_value.get("customTruncate").is_some().then(|| {
            Rc::new(|context: &TruncatePrimaryContext<'_>| {
                format!(
                    "{}{}",
                    context.text.to_uppercase(),
                    if context.is_selected { "!" } else { "" }
                )
            }) as Rc<dyn Fn(&TruncatePrimaryContext<'_>) -> String>
        });
        let layout = SelectListLayoutOptions {
            min_primary_column_width: layout_value["minPrimaryColumnWidth"]
                .as_u64()
                .map(|width| width as usize),
            max_primary_column_width: layout_value["maxPrimaryColumnWidth"]
                .as_u64()
                .map(|width| width as usize),
            truncate_primary,
        };
        let theme = SelectListTheme {
            selected_prefix: paint("36", "39"),
            selected_text: paint("36", "39"),
            description: paint("90", "39"),
            scroll_info: paint("33", "39"),
            no_match: paint("31", "39"),
        };

        let mut list = SelectList::new(
            items,
            case["maxVisible"].as_u64().expect("maxVisible") as usize,
            theme,
            layout,
        );
        if let Some(filter) = case["filter"].as_str() {
            list.set_filter(filter);
        }
        if let Some(selected) = case["selectedIndex"].as_u64() {
            list.set_selected_index(selected as usize);
        }
        for data in inputs(case) {
            list.handle_input(&data);
        }

        let actual: Vec<Vec<String>> = widths(case)
            .into_iter()
            .map(|width| list.render(width))
            .collect();
        let expected: Vec<Vec<String>> = case["renders"]
            .as_array()
            .expect("renders")
            .iter()
            .map(strings)
            .collect();
        compare("selectList", index, &expected, actual, &mut mismatches);
    }

    assert!(
        mismatches.is_empty(),
        "selectList: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn settings_list_matches_oracle() {
    let data = fixture();
    let cases = data["settingsList"].as_array().expect("settingsList");
    let mut mismatches = Vec::new();

    for (index, case) in cases.iter().enumerate() {
        let items: Vec<SettingItem> = case["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| SettingItem {
                id: item["id"].as_str().expect("id").to_string(),
                label: item["label"].as_str().expect("label").to_string(),
                description: item["description"].as_str().map(str::to_string),
                current_value: item["currentValue"]
                    .as_str()
                    .expect("currentValue")
                    .to_string(),
                values: item["values"].as_array().map(|values| {
                    values
                        .iter()
                        .map(|value| value.as_str().expect("value").to_string())
                        .collect()
                }),
                submenu: None,
            })
            .collect();

        let red = paint("31", "39");
        let green = paint("32", "39");
        let theme = SettingsListTheme {
            label: {
                let red = Rc::clone(&red);
                Rc::new(move |text: &str, selected: bool| {
                    let painted = red(text);
                    if selected {
                        format!("\x1b[1m{painted}\x1b[22m")
                    } else {
                        painted
                    }
                })
            },
            value: {
                let green = Rc::clone(&green);
                Rc::new(move |text: &str, selected: bool| {
                    let painted = green(text);
                    if selected {
                        format!("\x1b[1m{painted}\x1b[22m")
                    } else {
                        painted
                    }
                })
            },
            description: paint("90", "39"),
            cursor: "› ".to_string(),
            hint: paint("35", "39"),
        };

        let mut list = SettingsList::new(
            items,
            case["maxVisible"].as_u64().expect("maxVisible") as usize,
            theme,
            Box::new(|_, _| {}),
            Box::new(|| {}),
            SettingsListOptions {
                enable_search: case["enableSearch"].as_bool().expect("enableSearch"),
            },
        );
        for data in inputs(case) {
            list.handle_input(&data);
        }

        let actual: Vec<Vec<String>> = widths(case)
            .into_iter()
            .map(|width| list.render(width))
            .collect();
        let expected: Vec<Vec<String>> = case["renders"]
            .as_array()
            .expect("renders")
            .iter()
            .map(strings)
            .collect();
        compare("settingsList", index, &expected, actual, &mut mismatches);
    }

    assert!(
        mismatches.is_empty(),
        "settingsList: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn loader_matches_oracle() {
    let data = fixture();
    let cases = data["loader"].as_array().expect("loader");
    let mut mismatches = Vec::new();

    for (index, case) in cases.iter().enumerate() {
        let message = case["message"].as_str().expect("message");
        // Cancellable cases have no effective interval recorded; the loader default applies.
        let interval = case["intervalMs"].as_u64().unwrap_or(80);
        let frame_index = case["frameIndex"].as_u64().expect("frameIndex");
        let verbatim = case["verbatim"].as_bool().expect("verbatim");
        // `frames: null` with `verbatim: true` means an indicator holding the default frames.
        let indicator = verbatim.then(|| LoaderIndicator {
            frames: optional_strings(&case["frames"]),
            interval_ms: Some(interval),
        });

        let spinner = paint("36", "39");
        let dim = paint("90", "39");
        let loader: Box<dyn Component> = if case["cancellable"].as_bool() == Some(true) {
            let mut loader = CancellableLoader::new(None, spinner, dim, message, None);
            loader.start(0);
            // The frame index is reached by advancing the host clock, not by setting the frame.
            loader.tick(frame_index * interval);
            Box::new(loader)
        } else {
            let mut loader = Loader::new(None, spinner, dim, message, indicator);
            loader.start(0);
            loader.tick(frame_index * interval);
            Box::new(loader)
        };

        let actual: Vec<Vec<String>> = widths(case)
            .into_iter()
            .map(|width| loader.render(width))
            .collect();
        let expected: Vec<Vec<String>> = case["renders"]
            .as_array()
            .expect("renders")
            .iter()
            .map(strings)
            .collect();
        compare("loader", index, &expected, actual, &mut mismatches);
    }

    assert!(
        mismatches.is_empty(),
        "loader: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

/// A child that fills exactly the width it is given, so the scrollbar column shows in the output.
struct Fill;

impl Component for Fill {
    fn render(&self, width: usize) -> Vec<String> {
        vec!["x".repeat(width)]
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

fn scrollbar_from(text: &str) -> ScrollViewScrollbar {
    match text {
        "auto" => ScrollViewScrollbar::Auto,
        "always" => ScrollViewScrollbar::Always,
        _ => ScrollViewScrollbar::Hidden,
    }
}

fn child_of(lines: &[String]) -> SharedComponent {
    let text = lines.join("\n");
    Rc::new(RefCell::new(dpi_tui::components::basic::Text::new(
        text, 0, 0, None,
    )))
}

#[test]
fn scroll_view_render_matches_oracle() {
    let data = fixture();
    let cases = data["scrollView"]["renders"].as_array().expect("renders");
    let mut mismatches = Vec::new();

    for (index, case) in cases.iter().enumerate() {
        let fill = case["fill"].as_bool().expect("fill");
        let child: SharedComponent = if fill {
            Rc::new(RefCell::new(Fill))
        } else {
            child_of(&strings(&case["childLines"]))
        };
        let scrollbar = scrollbar_from(case["scrollbar"].as_str().expect("scrollbar"));
        let mut view = ScrollView::new(
            child,
            ScrollViewOptions {
                scrollbar,
                ..ScrollViewOptions::default()
            },
        );
        view.update_layout(4, 4);

        let actual: Vec<Vec<String>> = widths(case)
            .into_iter()
            .map(|width| view.render(width))
            .collect();
        let expected: Vec<Vec<String>> = case["renders"]
            .as_array()
            .expect("renders")
            .iter()
            .map(strings)
            .collect();
        compare(
            "scrollView.render",
            index,
            &expected,
            actual,
            &mut mismatches,
        );
    }

    assert!(
        mismatches.is_empty(),
        "scrollView render: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn scroll_view_state_matches_oracle() {
    let data = fixture();
    let cases = data["scrollView"]["traces"].as_array().expect("traces");
    let mut mismatches = Vec::new();

    for (index, case) in cases.iter().enumerate() {
        let options_value = &case["options"];
        let mut view = ScrollView::new(
            child_of(&[]),
            ScrollViewOptions {
                follow: if options_value["follow"].as_str() == Some("end") {
                    ScrollFollow::End
                } else {
                    ScrollFollow::None
                },
                primary: options_value["primary"].as_bool().unwrap_or(false),
                overscroll: if options_value["overscroll"].as_str() == Some("contain") {
                    ScrollOverscroll::Contain
                } else {
                    ScrollOverscroll::Chain
                },
                scrollbar: options_value["scrollbar"]
                    .as_str()
                    .map(scrollbar_from)
                    .unwrap_or_default(),
                scrollbar_hide_delay_ms: options_value["scrollbarHideDelayMs"].as_u64(),
                ..ScrollViewOptions::default()
            },
        );

        let states = case["states"].as_array().expect("states");
        for (op, expected) in case["ops"].as_array().expect("ops").iter().zip(states) {
            let mut returned: Option<f64> = None;
            match op["op"].as_str().expect("op") {
                "layout" => view.update_layout(
                    op["content"].as_u64().expect("content") as usize,
                    op["viewport"].as_u64().expect("viewport") as usize,
                ),
                "scrollTo" => view.scroll_to(
                    op["value"].as_f64().expect("value"),
                    ScrollToOptions {
                        disable_follow: op["disableFollow"].as_bool().unwrap_or(false),
                    },
                ),
                "scrollBy" => returned = Some(view.scroll_by(op["value"].as_f64().expect("value"))),
                "scrollToStart" => view.scroll_to_start(),
                "scrollToEnd" => view.scroll_to_end(),
                "setScrollbar" => {
                    view.set_scrollbar(scrollbar_from(op["value"].as_str().expect("value")))
                }
                "setScrollbarActive" => {
                    view.set_scrollbar_active(op["active"].as_bool().expect("active"))
                }
                other => panic!("unknown op {other}"),
            }

            let actual = format!(
                "scrollTop={} followingEnd={} viewportHeight={} scrollbarVisible={} scrollbarActive={} returned={:?}",
                view.scroll_top(),
                view.is_following_end(),
                view.viewport_height(),
                view.is_scrollbar_visible(),
                view.is_scrollbar_active(),
                returned
            );
            let expected_returned = expected["returned"].as_f64();
            let expected = format!(
                "scrollTop={} followingEnd={} viewportHeight={} scrollbarVisible={} scrollbarActive={} returned={:?}",
                expected["scrollTop"].as_u64().expect("scrollTop"),
                expected["followingEnd"].as_bool().expect("followingEnd"),
                expected["viewportHeight"].as_u64().expect("viewportHeight"),
                expected["scrollbarVisible"]
                    .as_bool()
                    .expect("scrollbarVisible"),
                expected["scrollbarActive"]
                    .as_bool()
                    .expect("scrollbarActive"),
                expected_returned
            );
            if actual != expected {
                mismatches.push(format!(
                    "scrollView.trace[{index}] op {:?}:\n  expected {expected}\n  actual   {actual}",
                    op["op"]
                ));
            }
        }
    }

    assert!(
        mismatches.is_empty(),
        "scrollView state: {} of {} traces differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn alt_screen_flash_matches_oracle() {
    let data = fixture();
    let cases = data["altScreenFlash"].as_array().expect("altScreenFlash");
    let mut mismatches = Vec::new();

    for (index, case) in cases.iter().enumerate() {
        let mut flash = AltScreenFlash::new(None);
        for message in strings(&case["messages"]) {
            flash.flash(message, 1000, 0);
        }
        let actual: Vec<Vec<String>> = widths(case)
            .into_iter()
            .map(|width| flash.render(width))
            .collect();
        let expected: Vec<Vec<String>> = case["renders"]
            .as_array()
            .expect("renders")
            .iter()
            .map(strings)
            .collect();
        compare("altScreenFlash", index, &expected, actual, &mut mismatches);
    }

    assert!(
        mismatches.is_empty(),
        "altScreenFlash: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

/// `Box`: padding, background painting, and the cache invalidation rules the original relies on.
///
/// The cache is the interesting part. The original keys it on the child-lines array identity, the
/// width, and a sample of the background painter's output, and `setBgFn` deliberately does not
/// invalidate. Every case below is a frame sequence from tools/suites/components.mjs, so a cache
/// that returns a stale frame shows up as a byte difference rather than as a missed repaint nobody
/// can see in a unit test.
#[test]
fn box_matches_oracle() {
    use dpi_tui::components::basic::{Box, Text};

    let data = fixture();
    let cases = data["box"].as_array().expect("box");
    let mut mismatches = Vec::new();

    for (index, case) in cases.iter().enumerate() {
        let label = case["label"].as_str().expect("label");
        let width = case["width"].as_u64().expect("width") as usize;
        let expected: Vec<Vec<String>> = case["renders"]
            .as_array()
            .expect("renders")
            .iter()
            .map(strings)
            .collect();

        let actual = match label {
            "empty with padding" => {
                let box_ = Box::new(1, 2, None);
                vec![box_.render(width)]
            }
            "child text change repaints" => {
                let mut box_ = Box::new(1, 1, None);
                let text = Rc::new(RefCell::new(Text::new("hello", 1, 1, None)));
                box_.add_child(Rc::clone(&text) as SharedComponent);
                let first = box_.render(width);
                text.borrow_mut().set_text("bye");
                vec![first, box_.render(width)]
            }
            "background painter swap repaints" => {
                let mut box_ = Box::new(0, 0, Some(paint("31", "39")));
                box_.add_child(Rc::new(RefCell::new(Text::new("x", 1, 1, None))) as SharedComponent);
                let first = box_.render(width);
                box_.set_bg(Some(paint("32", "39")));
                vec![first, box_.render(width)]
            }
            "stable frame with background" => {
                let mut box_ = Box::new(1, 1, Some(paint("36", "39")));
                box_.add_child(
                    Rc::new(RefCell::new(Text::new("stable", 1, 1, None))) as SharedComponent
                );
                let first = box_.render(width);
                vec![first, box_.render(width)]
            }
            "padding 0" | "padding 1" | "padding 2" => {
                let padding = label
                    .rsplit(' ')
                    .next()
                    .and_then(|value| value.parse().ok())
                    .expect("padding");
                let mut box_ = Box::new(padding, padding, None);
                box_.add_child(
                    Rc::new(RefCell::new(Text::new("ab", 1, 1, None))) as SharedComponent
                );
                vec![box_.render(width)]
            }
            "width below padding" => {
                let mut box_ = Box::new(3, 0, None);
                box_.add_child(
                    Rc::new(RefCell::new(Text::new("abcdef", 1, 1, None))) as SharedComponent
                );
                vec![box_.render(width)]
            }
            "two children then a removal" => {
                let mut box_ = Box::new(1, 0, None);
                let first = Rc::new(RefCell::new(Text::new("one", 1, 1, None))) as SharedComponent;
                let second = Rc::new(RefCell::new(Text::new("two", 1, 1, None))) as SharedComponent;
                box_.add_child(Rc::clone(&first));
                box_.add_child(second);
                let with_both = box_.render(width);
                box_.remove_child(&first);
                vec![with_both, box_.render(width)]
            }
            other => panic!("unhandled box case {other:?}"),
        };

        compare("box", index, &expected, actual, &mut mismatches);
    }

    assert!(
        mismatches.is_empty(),
        "box: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}
