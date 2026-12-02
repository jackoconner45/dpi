// Differential tests for the editor against the original TypeScript implementation.
//
// tools/suites/editor.mjs drives the real `Editor` with a scripted key sequence, records the full
// render plus the logical state after every step, and this test replays the same script through the
// port. Cursor columns in the fixture are UTF-8 byte offsets, which is the unit the port indexes by.

use dpi_tui::Component;
use dpi_tui::component::{MouseButton, MouseEvent, MouseEventType};
use dpi_tui::components::editor::{
    AutocompleteItem, AutocompleteProvider, AutocompleteSuggestions, CompletionResult, Editor,
    EditorOptions, EditorTheme, word_wrap_line,
};
use serde_json::Value;
use std::cell::RefCell;
use std::rc::Rc;

fn fixture() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/editor.json");
    let text = std::fs::read_to_string(path).expect("read editor.json");
    serde_json::from_str(&text).expect("parse editor.json")
}

fn string_array(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("array")
        .iter()
        .map(|item| item.as_str().expect("string").to_string())
        .collect()
}

/// Compare one recorded step with the port's state, collecting a description of each difference.
fn compare_state(
    editor: &Editor,
    expected: &Value,
    width: usize,
    context: &str,
    seen: &mut Vec<String>,
) {
    let text = expected["text"].as_str().expect("text");
    let lines = string_array(&expected["lines"]);
    let cursor_line = expected["cursor"]["line"].as_u64().expect("line") as usize;
    let cursor_col = expected["cursor"]["col"].as_u64().expect("col") as usize;
    let showing = expected["showingAutocomplete"].as_bool().expect("showing");
    let rendered = string_array(&expected["render"]);

    let mut differences = Vec::new();
    if editor.text() != text {
        differences.push(format!("text: expected {text:?}, got {:?}", editor.text()));
    }
    if editor.lines() != lines.as_slice() {
        differences.push(format!(
            "lines: expected {lines:?}, got {:?}",
            editor.lines()
        ));
    }
    if editor.cursor() != (cursor_line, cursor_col) {
        differences.push(format!(
            "cursor: expected ({cursor_line}, {cursor_col}), got {:?}",
            editor.cursor()
        ));
    }
    if editor.is_showing_autocomplete() != showing {
        differences.push(format!(
            "showingAutocomplete: expected {showing}, got {}",
            editor.is_showing_autocomplete()
        ));
    }
    let actual_render = editor.render(width);
    if actual_render != rendered {
        differences.push(format!(
            "render at width {width}: expected {rendered:?}, got {actual_render:?}"
        ));
    }

    for difference in differences {
        seen.push(format!("{context}: {difference}"));
    }
}

/// A provider that answers like the one the oracle suite installs.
struct CommandProvider;

fn command_items() -> Vec<AutocompleteItem> {
    vec![
        AutocompleteItem {
            value: "help".to_string(),
            label: "help".to_string(),
            description: Some("Show help".to_string()),
        },
        AutocompleteItem {
            value: "hello".to_string(),
            label: "hello".to_string(),
            description: None,
        },
        AutocompleteItem {
            value: "model".to_string(),
            label: "model".to_string(),
            description: Some("Select model".to_string()),
        },
        AutocompleteItem {
            value: "@alpha".to_string(),
            label: "alpha".to_string(),
            description: None,
        },
        AutocompleteItem {
            value: "@beta".to_string(),
            label: "beta".to_string(),
            description: None,
        },
    ]
}

fn at_prefix(text: &str) -> Option<&str> {
    let mut start = 0;
    for (index, ch) in text.char_indices() {
        if ch.is_whitespace() || ch == '，' || ch == '。' {
            start = index + ch.len_utf8();
        }
    }
    let token = &text[start..];
    token.starts_with('@').then_some(token)
}

fn trim_start(text: &str) -> &str {
    text.trim_start_matches(|ch: char| ch.is_whitespace())
}

impl AutocompleteProvider for CommandProvider {
    fn trigger_characters(&self) -> &[char] {
        &['@']
    }

    fn get_suggestions(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        _force: bool,
    ) -> Option<AutocompleteSuggestions> {
        let items = command_items();
        let line = lines.get(cursor_line).map_or("", String::as_str);
        let before = &line[..cursor_col.min(line.len())];

        if let Some(prefix) = at_prefix(before) {
            let filtered: Vec<AutocompleteItem> = items
                .iter()
                .filter(|item| item.value.starts_with(prefix))
                .cloned()
                .collect();
            return if filtered.is_empty() {
                None
            } else {
                Some(AutocompleteSuggestions {
                    items: filtered,
                    prefix: prefix.to_string(),
                })
            };
        }

        let trimmed = trim_start(before);
        if trimmed.starts_with('/') && !trimmed.contains(' ') {
            let query = &trimmed[1..];
            let filtered: Vec<AutocompleteItem> = items
                .iter()
                .filter(|item| item.value.starts_with(query))
                .cloned()
                .collect();
            return if filtered.is_empty() {
                None
            } else {
                Some(AutocompleteSuggestions {
                    items: filtered,
                    prefix: trimmed.to_string(),
                })
            };
        }
        None
    }

    fn apply_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        item: &AutocompleteItem,
        prefix: &str,
    ) -> CompletionResult {
        let line = lines.get(cursor_line).map_or("", String::as_str);
        let before_prefix = &line[..cursor_col - prefix.len()];
        let after = &line[cursor_col..];
        let mut new_lines = lines.to_vec();
        if prefix.starts_with('/') {
            new_lines[cursor_line] = format!("{before_prefix}{} {after}", item.value);
            CompletionResult {
                lines: new_lines,
                cursor_line,
                cursor_col: before_prefix.len() + item.value.len() + 1,
            }
        } else {
            new_lines[cursor_line] = format!("{before_prefix}{}{after}", item.value);
            CompletionResult {
                lines: new_lines,
                cursor_line,
                cursor_col: before_prefix.len() + item.value.len(),
            }
        }
    }

    fn should_trigger_file_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
    ) -> bool {
        let line = lines.get(cursor_line).map_or("", String::as_str);
        let before = &line[..cursor_col.min(line.len())];
        let trimmed = trim_start(before);
        !(trimmed.starts_with('/') && !trimmed.trim().contains(' '))
    }
}

#[test]
fn keystroke_scripts_match_oracle() {
    let data = fixture();
    let scripts = data["scripts"].as_array().expect("scripts");
    let mut seen = Vec::new();

    for script in scripts {
        let name = script["name"].as_str().expect("name");
        let width = script["width"].as_u64().expect("width") as usize;
        let padding_x = script["paddingX"].as_u64().unwrap_or(0) as usize;

        let submitted: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let changes: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

        let mut editor = Editor::new(
            EditorTheme::default(),
            EditorOptions {
                padding_x,
                autocomplete_max_visible: 5,
            },
        );
        editor.set_focused(script["focused"].as_bool().unwrap_or(true));
        {
            let submitted = Rc::clone(&submitted);
            editor.on_submit = Some(Box::new(move |text| {
                submitted.borrow_mut().push(text.to_string())
            }));
        }
        {
            let changes = Rc::clone(&changes);
            editor.on_change = Some(Box::new(move |text| {
                changes.borrow_mut().push(text.to_string())
            }));
        }
        if script["provider"].as_bool().expect("provider") {
            editor.set_autocomplete_provider(Box::new(CommandProvider));
        }
        for entry in string_array(&script["history"]) {
            editor.add_to_history(&entry);
        }
        if let Some(initial) = script["initialText"].as_str() {
            editor.set_text(initial);
        }
        submitted.borrow_mut().clear();
        changes.borrow_mut().clear();

        for step in script["steps"].as_array().expect("steps") {
            let keys = step["keys"].as_str().expect("keys");
            if !keys.is_empty() {
                editor.handle_input(keys);
            }
            compare_state(
                &editor,
                step,
                width,
                &format!("{name} after {keys:?}"),
                &mut seen,
            );
        }

        let expected_submitted = string_array(&script["submitted"]);
        if *submitted.borrow() != expected_submitted {
            seen.push(format!(
                "{name}: submitted expected {expected_submitted:?}, got {:?}",
                submitted.borrow()
            ));
        }
        let expected_changes = string_array(&script["changes"]);
        if *changes.borrow() != expected_changes {
            seen.push(format!(
                "{name}: changes expected {expected_changes:?}, got {:?}",
                changes.borrow()
            ));
        }
    }

    assert!(
        seen.is_empty(),
        "editor scripts differ in {} places:\n{}",
        seen.len(),
        seen.iter().take(40).cloned().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn mouse_clicks_match_oracle() {
    let data = fixture();
    let cases = data["mouse"].as_array().expect("mouse");
    let mut seen = Vec::new();

    for case in cases {
        let name = case["name"].as_str().expect("name");
        let width = case["width"].as_u64().expect("width") as usize;
        let mut editor = Editor::new(EditorTheme::default(), EditorOptions::default());
        editor.set_focused(true);
        if case["provider"].as_bool().unwrap_or(false) {
            editor.set_autocomplete_provider(Box::new(CommandProvider));
        }
        if let Some(initial) = case["initialText"].as_str() {
            editor.set_text(initial);
        }
        for keys in string_array(&case["keys"]) {
            editor.handle_input(&keys);
        }
        // Rendering records the row count the click handler maps rows through.
        editor.render(width);

        let x = case["click"]["x"].as_i64().expect("x") as isize;
        let y = case["click"]["y"].as_i64().expect("y") as isize;
        let event = MouseEvent {
            kind: MouseEventType::Click,
            button: MouseButton::Left,
            x,
            y,
            screen_x: x,
            screen_y: y,
            width,
            height: 24,
            shift: false,
            alt: false,
            ctrl: false,
            wheel_delta: None,
            click_count: None,
        };
        let result = editor.handle_mouse(event);
        let expected_handled = case["handled"].as_bool().expect("handled");
        if result.handled != expected_handled {
            seen.push(format!(
                "{name}: handled expected {expected_handled}, got {}",
                result.handled
            ));
        }
        let expected_focus = case["focus"].as_bool().expect("focus");
        if result.focus != expected_focus {
            seen.push(format!(
                "{name}: focus expected {expected_focus}, got {}",
                result.focus
            ));
        }
        compare_state(&editor, &case["after"], width, name, &mut seen);
    }

    assert!(
        seen.is_empty(),
        "editor mouse cases differ:\n{}",
        seen.join("\n")
    );
}

#[test]
fn word_wrap_matches_oracle() {
    let data = fixture();
    let cases = data["wrap"].as_array().expect("wrap");
    let mut seen = Vec::new();

    for case in cases {
        let line = case["line"].as_str().expect("line");
        let width = case["width"].as_u64().expect("width") as usize;
        let expected: Vec<(String, usize, usize)> = case["chunks"]
            .as_array()
            .expect("chunks")
            .iter()
            .map(|chunk| {
                (
                    chunk["text"].as_str().expect("text").to_string(),
                    chunk["start"].as_u64().expect("start") as usize,
                    chunk["end"].as_u64().expect("end") as usize,
                )
            })
            .collect();

        let actual: Vec<(String, usize, usize)> = word_wrap_line(line, width, None)
            .into_iter()
            .map(|chunk| (chunk.text, chunk.start, chunk.end))
            .collect();
        if actual != expected {
            seen.push(format!(
                "wrap {line:?} at {width}: expected {expected:?}, got {actual:?}"
            ));
        }
    }

    assert!(seen.is_empty(), "word wrap differs:\n{}", seen.join("\n"));
}
