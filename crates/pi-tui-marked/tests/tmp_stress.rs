#[path = "support/latex.rs"]
mod latex;
#[path = "support/project.rs"]
mod project;

use pi_tui_marked::{Lexer, Options, Overrides, TokenTree};
use serde_json::Value;

const EXTENSIONS: [&dyn pi_tui_marked::TokenizerExtension; 2] =
    [&latex::LatexBlock, &latex::LatexInline];

fn run(
    options: Options,
    overrides: Overrides,
    extensions: &[&dyn pi_tui_marked::TokenizerExtension],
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
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default()
    })
}

#[test]
fn stress() {
    let data: Value =
        serde_json::from_str(&std::fs::read_to_string("/tmp/stress.json").unwrap()).unwrap();
    let docs = data["docs"].as_array().unwrap();
    let mut failures = Vec::new();
    for entry in docs {
        let doc = entry["doc"].as_str().unwrap();
        match run(Options::default(), Overrides::default(), &[], doc) {
            Ok(tree) => {
                let actual = project::tree(&tree);
                if actual != entry["base"] {
                    failures.push(format!(
                        "base {doc:?}\n  expected {}\n  got      {}",
                        entry["base"], actual
                    ));
                }
            }
            Err(e) => failures.push(format!("base {doc:?} panicked: {e}")),
        }
        match run(Options::default(), Overrides::TUI, &EXTENSIONS, doc) {
            Ok(tree) => {
                let actual = project::tree(&tree);
                if actual != entry["tui"] {
                    failures.push(format!(
                        "tui {doc:?}\n  expected {}\n  got      {}",
                        entry["tui"], actual
                    ));
                }
            }
            Err(e) => failures.push(format!("tui {doc:?} panicked: {e}")),
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} differ:\n{}",
        failures.len(),
        docs.len() * 2,
        failures
            .iter()
            .take(6)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n")
    );
}
