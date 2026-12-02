// Differential tests for the autocomplete layer against the original library.
//
// Every expectation comes from `tools/suites/autocomplete.mjs`, which drives the original TypeScript
// against the checked-in fixture tree, a faked `fd` and `$HOME` pointed at that tree. The suite
// writes the tree's absolute path as `<tree>`; [`with_tree`] substitutes this checkout's path, so the
// fixture stays valid on another machine.

use dpi_tui::autocomplete::{
    ASCII_PRINTABLE, ArgumentCompletions, AutocompleteItem, AutocompleteProvider,
    CombinedAutocompleteProvider, CommandEntry, FileSearch, SearchEntry, SearchRequest,
    SlashCommand, basename, dirname, expand_home_path, extract_at_prefix, extract_path_prefix,
    fd_arguments, is_autocomplete_separator, join_path, locale_compare, normalize_path,
    score_entry,
};
use serde_json::Value;
use std::cell::RefCell;
use std::rc::Rc;

fn fixture() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/autocomplete.json"
    );
    let text = std::fs::read_to_string(path).expect("read autocomplete.json");
    serde_json::from_str(&text).expect("parse autocomplete.json")
}

/// The fixture tree this checkout has.
fn tree() -> String {
    concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/autocomplete-tree"
    )
    .to_string()
}

/// Replace the fixture's `<tree>` placeholder with this checkout's tree path.
fn with_tree(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace("<tree>", &tree())),
        Value::Array(items) => Value::Array(items.iter().map(with_tree).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), with_tree(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A command list built from the suite's `COMMANDS`.
fn commands() -> Vec<CommandEntry> {
    vec![
        CommandEntry::Command(SlashCommand::new("help").with_description("Show help")),
        CommandEntry::Command(
            SlashCommand::new("model")
                .with_description("Select model")
                .with_argument_hint("<name>")
                .with_argument_completions(argument_completions()),
        ),
        CommandEntry::Command(SlashCommand::new("skill:deploy").with_description("Deploy")),
        CommandEntry::Command(SlashCommand::new("skill:destroy")),
        CommandEntry::Item(AutocompleteItem::new("quit", "quit")),
    ]
}

/// The `model` argument completer from the suite.
fn argument_completions() -> ArgumentCompletions {
    Box::new(|prefix| {
        let items = vec![
            AutocompleteItem::new("gpt-5", "gpt-5").with_description("Fast"),
            AutocompleteItem::new("gpt-4o", "gpt-4o"),
        ];
        let filtered: Vec<AutocompleteItem> = items
            .into_iter()
            .filter(|item| item.value.starts_with(prefix))
            .collect();
        (!filtered.is_empty()).then_some(filtered)
    })
}

fn items(value: &Value) -> Vec<AutocompleteItem> {
    value
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| AutocompleteItem {
            value: item["value"].as_str().expect("value").to_string(),
            label: item["label"].as_str().expect("label").to_string(),
            description: item["description"].as_str().map(str::to_string),
        })
        .collect()
}

fn report(name: &str, mismatches: Vec<String>, total: usize) {
    assert!(
        mismatches.is_empty(),
        "{name}: {} of {total} cases differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn separator_predicate_matches_oracle() {
    let data = fixture();
    let expected: Vec<u32> = data["separators"]
        .as_array()
        .expect("separators")
        .iter()
        .map(|code| code.as_u64().expect("code point") as u32)
        .collect();
    let mut mismatches = Vec::new();
    for code in 0..=0x10ffffu32 {
        let Some(ch) = char::from_u32(code) else {
            continue;
        };
        let actual = is_autocomplete_separator(ch);
        let expected = expected.binary_search(&code).is_ok();
        if actual != expected && mismatches.len() < 20 {
            mismatches.push(format!("U+{code:04X}: expected {expected}, got {actual}"));
        }
    }
    report("is_autocomplete_separator", mismatches, expected.len());
}

#[test]
fn token_extraction_matches_oracle() {
    let data = fixture();
    let cases = data["tokens"].as_array().expect("tokens");
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().expect("text");
        let expected_at = case["atPrefix"].as_str();
        let expected_path = case["pathPrefix"].as_str();
        let expected_forced = case["forcedPrefix"].as_str();

        let actual_at = extract_at_prefix(text);
        if actual_at != expected_at {
            mismatches.push(format!(
                "atPrefix {text:?}: expected {expected_at:?}, got {actual_at:?}"
            ));
        }
        let actual_path = extract_path_prefix(text, false);
        if actual_path != expected_path {
            mismatches.push(format!(
                "pathPrefix {text:?}: expected {expected_path:?}, got {actual_path:?}"
            ));
        }
        let actual_forced = extract_path_prefix(text, true);
        if actual_forced != expected_forced {
            mismatches.push(format!(
                "forcedPrefix {text:?}: expected {expected_forced:?}, got {actual_forced:?}"
            ));
        }
    }
    report("token extraction", mismatches, cases.len());
}

#[test]
fn path_helpers_match_oracle() {
    let data = fixture();
    let cases = data["paths"].as_array().expect("paths");
    let mut mismatches = Vec::new();
    for case in cases {
        let operation = case["op"].as_str().expect("op");
        let args: Vec<&str> = case["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|arg| arg.as_str().expect("arg"))
            .collect();
        let expected = case["result"].as_str().expect("result");

        let actual = match operation {
            "join" => join_path(&args),
            "dirname" => dirname(args[0]).to_string(),
            "basename" => basename(args[0]).to_string(),
            "normalize" => normalize_path(args[0]),
            other => panic!("unknown path operation {other}"),
        };
        if actual != expected {
            mismatches.push(format!(
                "{operation} {args:?}: expected {expected:?}, got {actual:?}"
            ));
        }
    }
    report("path helpers", mismatches, cases.len());
}

#[test]
fn ascii_primary_order_matches_oracle() {
    let data = fixture();
    let expected: String = data["asciiOrder"]
        .as_array()
        .expect("asciiOrder")
        .iter()
        .map(|ch| ch.as_str().expect("character"))
        .collect();

    let mut actual: Vec<char> = ASCII_PRINTABLE.chars().collect();
    actual.sort_by(|left, right| locale_compare(&left.to_string(), &right.to_string()));
    let actual: String = actual.into_iter().collect();
    assert_eq!(actual, expected);
}

#[test]
fn collation_matches_oracle() {
    let data = fixture();
    let cases = data["collation"].as_array().expect("collation");
    let mut mismatches = Vec::new();
    for case in cases {
        let names: Vec<String> = case["names"]
            .as_array()
            .expect("names")
            .iter()
            .map(|name| name.as_str().expect("name").to_string())
            .collect();
        let expected: Vec<String> = case["sorted"]
            .as_array()
            .expect("sorted")
            .iter()
            .map(|name| name.as_str().expect("name").to_string())
            .collect();
        let mut actual = names.clone();
        actual.sort_by(|left, right| locale_compare(left, right));
        if actual != expected {
            mismatches.push(format!(
                "names {names:?}\n  expected {expected:?}\n  actual   {actual:?}"
            ));
        }
    }
    report("locale_compare", mismatches, cases.len());
}

#[test]
fn file_listings_match_oracle() {
    let data = with_tree(&fixture());
    let cases = data["fileSuggestions"].as_array().expect("fileSuggestions");
    let provider = CombinedAutocompleteProvider::new(Vec::new(), tree()).with_home(tree());
    let mut mismatches = Vec::new();
    for case in cases {
        let prefix = case["prefix"].as_str().expect("prefix");
        let expected = items(&case["items"]);
        let actual = provider.file_suggestions(prefix);
        if actual != expected {
            mismatches.push(format!(
                "prefix {prefix:?}\n  expected {expected:?}\n  actual   {actual:?}"
            ));
        }
    }
    report("fileSuggestions", mismatches, cases.len());
}

#[test]
fn attachment_suggestions_match_oracle() {
    let data = with_tree(&fixture());
    let cases = data["fuzzy"].as_array().expect("fuzzy");
    let mut mismatches = Vec::new();
    for case in cases {
        // The fixture drives the original through a fake fd; the port's searches are answered by the
        // same canned listing, reconstructed from the walks the original performed.
        let line = case["line"].as_str().expect("line");
        let expected_prefix = case["prefix"].as_str();
        let expected = items(&case["items"]);

        let walks = case["walks"].as_array().expect("walks");
        let provider = provider_with(FakeSearch::from_walks(walks));
        let suggestions = provider.get_suggestions(&[line.to_string()], 0, line.len(), false);

        match (suggestions, expected_prefix) {
            (None, None) => {}
            (Some(suggestions), Some(expected_prefix)) => {
                if suggestions.prefix != expected_prefix || suggestions.items != expected {
                    mismatches.push(format!(
                        "line {line:?}\n  expected prefix {expected_prefix:?} items {expected:?}\n  \
                         actual   prefix {:?} items {:?}",
                        suggestions.prefix, suggestions.items
                    ));
                }
            }
            (actual, expected) => mismatches.push(format!(
                "line {line:?}: expected prefix {expected:?}, got {actual:?}"
            )),
        }
    }
    report("fuzzy suggestions", mismatches, cases.len());
}

#[test]
fn fd_arguments_match_oracle() {
    let data = with_tree(&fixture());
    let cases = data["fdQueries"].as_array().expect("fdQueries");
    let mut mismatches = Vec::new();
    for case in cases {
        let line = case["line"].as_str().expect("line");
        let expected: Vec<Vec<String>> = case["walks"]
            .as_array()
            .expect("walks")
            .iter()
            .map(|args| {
                args.as_array()
                    .expect("args")
                    .iter()
                    .map(|arg| arg.as_str().expect("arg").to_string())
                    .collect()
            })
            .collect();

        // The provider's own walk requests, rendered as argv: the search backend is the only public
        // seam that sees them, so a recording one is how the test reaches `fd_arguments`.
        let recorder = RecordingSearch::default();
        let requests = recorder.requests.clone();
        let provider = CombinedAutocompleteProvider::new(commands(), tree())
            .with_home(tree())
            .with_file_search(Box::new(recorder));
        provider.get_suggestions(&[line.to_string()], 0, line.len(), false);

        let actual: Vec<Vec<String>> = requests
            .borrow()
            .iter()
            .map(|walk| {
                fd_arguments(&SearchRequest {
                    base_dir: &walk.base_dir,
                    query: &walk.query,
                    max_results: walk.max_results,
                    max_depth: walk.max_depth,
                })
            })
            .collect();
        if actual != expected {
            mismatches.push(format!(
                "line {line:?}\n  expected {expected:?}\n  actual   {actual:?}"
            ));
        }
    }
    report("fd arguments", mismatches, cases.len());
}

#[test]
fn home_expansion_matches_oracle() {
    let data = with_tree(&fixture());
    let cases = data["home"].as_array().expect("home");
    let mut mismatches = Vec::new();
    for case in cases {
        let path = case["path"].as_str().expect("path");
        let expected = case["result"].as_str().expect("result");
        let actual = expand_home_path(&tree(), path);
        if actual != expected {
            mismatches.push(format!(
                "path {path:?}: expected {expected:?}, got {actual:?}"
            ));
        }
    }
    report("expand_home_path", mismatches, cases.len());
}

#[test]
fn entry_scoring_matches_oracle() {
    let data = fixture();
    let cases = data["scoring"].as_array().expect("scoring");
    let mut mismatches = Vec::new();
    for case in cases {
        let path = case["path"].as_str().expect("path");
        let query = case["query"].as_str().expect("query");
        let is_directory = case["isDirectory"].as_bool().expect("isDirectory");
        let expected = case["score"].as_u64().expect("score") as u32;
        let actual = score_entry(path, query, is_directory);
        if actual != expected {
            mismatches.push(format!(
                "path {path:?} query {query:?} dir {is_directory}: expected {expected}, got {actual}"
            ));
        }
    }
    report("score_entry", mismatches, cases.len());
}

#[test]
fn apply_completion_matches_oracle() {
    let data = fixture();
    let cases = data["completions"].as_array().expect("completions");
    let provider = CombinedAutocompleteProvider::new(Vec::new(), tree());
    let mut mismatches = Vec::new();
    for case in cases {
        let lines: Vec<String> = case["lines"]
            .as_array()
            .expect("lines")
            .iter()
            .map(|line| line.as_str().expect("line").to_string())
            .collect();
        let cursor_line = case["cursorLine"].as_u64().expect("cursorLine") as usize;
        let cursor_col = case["cursorCol"].as_u64().expect("cursorCol") as usize;
        let prefix = case["prefix"].as_str().expect("prefix");
        let item = items(&Value::Array(vec![case["item"].clone()]))
            .pop()
            .expect("item");

        let expected_lines: Vec<String> = case["result"]["lines"]
            .as_array()
            .expect("lines")
            .iter()
            .map(|line| line.as_str().expect("line").to_string())
            .collect();
        let expected_col = case["result"]["cursorCol"].as_u64().expect("cursorCol") as usize;

        let actual = provider.apply_completion(&lines, cursor_line, cursor_col, &item, prefix);
        if actual.lines != expected_lines
            || actual.cursor_line != cursor_line
            || actual.cursor_col != expected_col
        {
            mismatches.push(format!(
                "lines {lines:?} col {cursor_col} prefix {prefix:?} item {item:?}\n  \
                 expected {expected_lines:?} col {expected_col}\n  \
                 actual   {:?} col {}",
                actual.lines, actual.cursor_col
            ));
        }
    }
    report("apply_completion", mismatches, cases.len());
}

#[test]
fn provider_suggestions_match_oracle() {
    let data = with_tree(&fixture());
    let cases = data["suggestions"].as_array().expect("suggestions");
    let mut mismatches = Vec::new();
    for case in cases {
        let lines: Vec<String> = case["lines"]
            .as_array()
            .expect("lines")
            .iter()
            .map(|line| line.as_str().expect("line").to_string())
            .collect();
        let cursor_line = case["cursorLine"].as_u64().expect("cursorLine") as usize;
        let cursor_col = case["cursorCol"].as_u64().expect("cursorCol") as usize;
        let force = case["force"].as_bool().expect("force");

        // The case's attachment searches are answered from the walks the original ran.
        let walks = case
            .get("walks")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let search = FakeSearch::from_walks(walks);
        let provider = provider_with(search).with_home(tree());

        let actual = provider.get_suggestions(&lines, cursor_line, cursor_col, force);
        let expected = &case["result"];
        let matches = match (&actual, expected.is_null()) {
            (None, true) => true,
            (Some(actual), false) => {
                actual.prefix == expected["prefix"].as_str().expect("prefix")
                    && actual.items == items(&expected["items"])
            }
            _ => false,
        };
        if !matches {
            mismatches.push(format!(
                "lines {lines:?} col {cursor_col} force {force}\n  expected {expected}\n  \
                 actual   {actual:?}"
            ));
        }
    }
    report("provider suggestions", mismatches, cases.len());
}

#[test]
fn should_trigger_file_completion_matches_oracle() {
    let data = with_tree(&fixture());
    let cases = data["shouldTrigger"].as_array().expect("shouldTrigger");
    let provider = provider_with(FakeSearch::default()).with_home(tree());
    let mut mismatches = Vec::new();
    for case in cases {
        let lines: Vec<String> = case["lines"]
            .as_array()
            .expect("lines")
            .iter()
            .map(|line| line.as_str().expect("line").to_string())
            .collect();
        let cursor_line = case["cursorLine"].as_u64().expect("cursorLine") as usize;
        let cursor_col = case["cursorCol"].as_u64().expect("cursorCol") as usize;
        let expected = case["result"].as_bool().expect("result");
        let actual = provider.should_trigger_file_completion(&lines, cursor_line, cursor_col);
        if actual != expected {
            mismatches.push(format!(
                "lines {lines:?} col {cursor_col}: expected {expected}, got {actual}"
            ));
        }
    }
    report("should_trigger_file_completion", mismatches, cases.len());
}

// Helpers below: the fixture's fake fd, replayed on the Rust side.

/// One recorded walk, owned so it can outlive the call that made it.
#[derive(Clone, PartialEq, Eq)]
struct RecordedWalk {
    base_dir: String,
    query: String,
    max_results: usize,
    max_depth: Option<usize>,
}

/// A backend that records the walks it receives and answers nothing.
#[derive(Clone, Default)]
struct RecordingSearch {
    requests: Rc<RefCell<Vec<RecordedWalk>>>,
}

impl FileSearch for RecordingSearch {
    fn search(&self, request: &SearchRequest<'_>) -> Vec<SearchEntry> {
        self.requests.borrow_mut().push(RecordedWalk {
            base_dir: request.base_dir.to_string(),
            query: request.query.to_string(),
            max_results: request.max_results,
            max_depth: request.max_depth,
        });
        Vec::new()
    }
}

/// A backend that answers each walk with what the original's fake fd printed for it.
#[derive(Default)]
struct FakeSearch {
    /// (base directory suffix relative to the tree, depth limit) -> printed lines.
    listings: Vec<(String, Option<usize>, Vec<String>)>,
}

impl FakeSearch {
    /// Rebuild the fake fd's answers from the argv list the original ran.
    ///
    /// The suite's fake fd is driven by the `--base-directory` it is given, so replaying it means
    /// looking up the same directory here.
    fn from_walks(walks: &[Value]) -> Self {
        let mut listings = Vec::new();
        for walk in walks {
            let Some(args) = walk.get("args").and_then(Value::as_array) else {
                continue;
            };
            let args = with_tree(&Value::Array(args.clone()));
            let args = args.as_array().expect("args array");
            let base = args
                .iter()
                .position(|arg| arg.as_str() == Some("--base-directory"))
                .and_then(|index| args.get(index + 1))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let depth = args
                .iter()
                .position(|arg| arg.as_str() == Some("--max-depth"))
                .map(|index| {
                    args.get(index + 1)
                        .and_then(Value::as_str)
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(0)
                });
            let listing = listing_for(&base, depth);
            listings.push((base, depth, listing));
        }
        Self { listings }
    }
}

impl FileSearch for FakeSearch {
    fn search(&self, request: &SearchRequest<'_>) -> Vec<SearchEntry> {
        let listing = self
            .listings
            .iter()
            .find(|(base, depth, _)| base == request.base_dir && *depth == request.max_depth);
        match listing {
            Some((_, _, lines)) => lines
                .iter()
                .map(|line| SearchEntry {
                    path: line.clone(),
                    is_directory: line.ends_with('/'),
                })
                .collect(),
            None => Vec::new(),
        }
    }
}

/// What the suite's fake fd prints for a walk of `base` at `depth`, transcribed from it.
fn listing_for(base: &str, depth: Option<usize>) -> Vec<String> {
    let relative = base.strip_prefix(&tree()).unwrap_or(base);
    let relative = relative.trim_start_matches('/');
    let scoped = if relative.is_empty() {
        String::new()
    } else {
        format!("{}/", relative.trim_end_matches('/'))
    };
    let listing: &[&str] = match scoped.as_str() {
        "" => &[
            "a.txt",
            "README.md",
            "src/",
            "src/main.rs",
            "src/lib.rs",
            "src/util/",
            "src/util/helper.rs",
            "dir one/",
            "dir one/inside.txt",
            "deep/",
            "deep/nested/",
            "deep/nested/nested.rs",
            ".git/",
            ".git/config",
        ],
        "src/" => &["main.rs", "lib.rs", "util/", "util/helper.rs"],
        "dir one/" => &["inside.txt"],
        "deep/" => &["nested/", "nested/nested.rs"],
        _ => &[],
    };
    listing
        .iter()
        .filter(|line| match depth {
            Some(1) => !line.trim_end_matches('/').contains('/'),
            _ => true,
        })
        .map(|line| (*line).to_string())
        .collect()
}

/// The fixture's provider: the same commands, tree and fake fd.
fn provider_with(search: FakeSearch) -> CombinedAutocompleteProvider {
    CombinedAutocompleteProvider::new(commands(), tree())
        .with_home(tree())
        .with_file_search(Box::new(search))
}
