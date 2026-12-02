// Differential tests against golden token trees extracted from the original library.
//
// `tools/gen-golden.mjs markdown` runs marked 18 (and, for the `tui` trees, the instance
// `packages/tui/src/components/markdown.ts` builds: the CJK-friendly `emStrong`, the strict `del`,
// the CJK-stopping `url`, and the `latex` extensions) over the corpus in
// `tools/suites/markdown-corpus.mjs`. A failure here means the port disagrees with marked, not
// that a hand-written expectation is stale.

#[path = "support/latex.rs"]
mod latex;
#[path = "support/project.rs"]
mod project;

use dpi_tui_marked::{ExtensionLevel, Lexer, Options, Overrides, Token, TokenTree, lex};
use serde_json::Value;

fn fixture() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/markdown.json");
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read markdown.json: {error}; run tools/gen-golden.mjs"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse markdown.json: {error}"))
}

/// The extensions the TUI registers: `latexBlock` at block level, `latex` inline.
const EXTENSIONS: [&dyn dpi_tui_marked::TokenizerExtension; 2] =
    [&latex::LatexBlock, &latex::LatexInline];

/// The first place two JSON values disagree, as `path: expected != actual`.
fn first_difference(expected: &Value, actual: &Value, path: &str) -> Option<String> {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            for (key, value) in expected {
                match actual.get(key) {
                    Some(other) => {
                        if let Some(difference) =
                            first_difference(value, other, &format!("{path}.{key}"))
                        {
                            return Some(difference);
                        }
                    }
                    None => return Some(format!("{path}.{key}: expected {value}, missing")),
                }
            }
            for key in actual.keys() {
                if !expected.contains_key(key) {
                    return Some(format!("{path}.{key}: unexpected {key}"));
                }
            }
            None
        }
        (Value::Array(expected), Value::Array(actual)) => {
            if expected.len() != actual.len() {
                return Some(format!(
                    "{path}.len: expected {}, got {}",
                    expected.len(),
                    actual.len()
                ));
            }
            for (index, (expected, actual)) in expected.iter().zip(actual).enumerate() {
                if let Some(difference) =
                    first_difference(expected, actual, &format!("{path}[{index}]"))
                {
                    return Some(difference);
                }
            }
            None
        }
        (expected, actual) if expected == actual => None,
        (expected, actual) => Some(format!("{path}: expected {expected}, got {actual}")),
    }
}

fn compare(
    label: &str,
    doc: &str,
    actual: &TokenTree,
    expected: &Value,
    failures: &mut Vec<String>,
) {
    let actual = project::tree(actual);
    if let Some(difference) = first_difference(expected, &actual, "") {
        failures.push(format!("{label} {doc:?}\n  {difference}"));
    }
}

/// Lex one document, turning a panic into the message it carried.
fn run(
    options: Options,
    overrides: Overrides,
    extensions: &[&dyn dpi_tui_marked::TokenizerExtension],
    doc: &str,
) -> Result<TokenTree, String> {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Lexer::new(options, overrides, extensions).lex(doc)
    }));
    std::panic::set_hook(hook);
    result.map_err(|payload| {
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|text| text.to_string()))
            .unwrap_or_else(|| "panicked".to_string())
    })
}

#[test]
fn the_corpus_covers_what_it_claims_to() {
    let data = fixture();
    let docs = data["docs"].as_array().expect("docs array");
    assert!(
        docs.len() >= 300,
        "the corpus shrank to {} documents",
        docs.len()
    );
}

#[test]
fn token_trees_match_the_oracle_for_every_document() {
    let data = fixture();
    let docs = data["docs"].as_array().expect("docs array");
    let mut failures: Vec<String> = Vec::new();

    for entry in docs {
        let doc = entry["doc"].as_str().expect("doc string");
        // A panic must not hide the rest of the corpus: it is a failure for this document only.
        let base = run(Options::default(), Overrides::default(), &[], doc);
        match base {
            Ok(tree) => compare("base", doc, &tree, &entry["base"], &mut failures),
            Err(message) => failures.push(format!("base {doc:?}\n  panicked: {message}")),
        }

        let tui = run(Options::default(), Overrides::TUI, &EXTENSIONS, doc);
        match tui {
            Ok(tree) => compare("tui", doc, &tree, &entry["tui"], &mut failures),
            Err(message) => failures.push(format!("tui {doc:?}\n  panicked: {message}")),
        }
    }

    assert!(
        failures.is_empty(),
        "{} of {} comparisons differ:\n\n{}",
        failures.len(),
        docs.len() * 2,
        failures
            .iter()
            .take(12)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n")
    );
}

#[test]
fn the_extension_hook_runs_only_at_its_own_level() {
    // A block extension sees block source and an inline one sees inline source; a probe that
    // matches `@@` shows which list ran at which level.
    #[derive(Debug)]
    struct Probe(ExtensionLevel);

    impl dpi_tui_marked::TokenizerExtension for Probe {
        fn name(&self) -> &str {
            "probe"
        }

        fn level(&self) -> ExtensionLevel {
            self.0
        }

        fn tokenize(&self, src: &str, _tokens: &[Token]) -> Option<Token> {
            src.starts_with("@@").then(|| {
                Token::Extension(dpi_tui_marked::Extension {
                    name: "probe".to_string(),
                    raw: "@@".to_string(),
                    text: "probe".to_string(),
                    pending: None,
                })
            })
        }
    }

    let block = Probe(ExtensionLevel::Block);
    let tree = Lexer::new(Options::default(), Overrides::default(), &[&block]).lex("@@ hi");
    assert_eq!(tree.tokens.first().map(Token::type_name), Some("probe"));
    assert_eq!(tree.tokens.len(), 2, "the rest is a paragraph");

    let inline = Probe(ExtensionLevel::Inline);
    let tree = Lexer::new(Options::default(), Overrides::default(), &[&inline]).lex("@@ hi");
    assert_eq!(
        tree.tokens.len(),
        1,
        "an inline probe does not consume block source"
    );
    let paragraph = match &tree.tokens[0] {
        Token::Paragraph(paragraph) => paragraph,
        other => panic!("expected a paragraph, got {}", other.type_name()),
    };
    assert_eq!(
        paragraph.tokens.first().map(Token::type_name),
        Some("probe")
    );
}

#[test]
fn plain_lex_matches_the_default_grammar() {
    let tree = lex("# a\n\nb *c*");
    assert_eq!(tree.tokens.len(), 3);
}
