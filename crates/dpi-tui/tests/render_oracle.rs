// End-to-end differential test: the exact bytes each renderer writes for scripted scenarios.
//
// Every expected stream in the fixture was recorded from the original TypeScript renderer driven by
// the same script, so a failure means the port emits a different byte stream - which is the whole
// requirement, because the renderer's next frame depends on the previous bytes.
//
// Two families are covered. The first (`main-*`, `alt-*`) drives both renderers over the plain
// document arrangement at many sizes, with styled content, differential repaint, resize and typed
// input; these are the scenarios the fullscreen renderer reproduced before its layout pipeline was
// wired, and they must stay byte-identical. The second (`alt-layout-*`) drives the layout pipeline:
// scrolling, scrollbars, overscroll chaining, selection, search, the jump-to-end label, Kitty
// cropping, and a view-only frame that reuses the previous layout cache.
//
// The layout scenarios carry their own tree description and steps in the fixture, because the suite
// records them from a structured recipe; the older scenarios record only their streams, so
// `steps_for` derives their recipes from the name. Keep both in sync with `tools/suites/render.mjs`.

use dpi_tui::components::scroll_view::ScrollOverscroll;
use dpi_tui::render_oracle::{LayoutOptions, LayoutTree, NestedLayout, OracleStep};
use dpi_tui::{ScrollFollow, ScrollViewScrollbar};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
    let text = std::fs::read_to_string(format!("{path}{name}.json"))
        .unwrap_or_else(|error| panic!("read fixture {name}.json: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture {name}.json: {error}"))
}

/// What a scenario does between frames.
#[derive(Debug, Clone)]
enum Step {
    Resize(usize, usize),
    Input(String),
    SetLines(Vec<String>),
    Nothing,
}

impl From<&Step> for OracleStep {
    fn from(step: &Step) -> Self {
        match step {
            Step::Resize(width, height) => OracleStep::Resize(*width, *height),
            Step::Input(data) => OracleStep::Input(data.clone()),
            Step::SetLines(lines) => OracleStep::SetLines(lines.clone()),
            Step::Nothing => OracleStep::Nothing,
        }
    }
}

/// A scenario as recorded by the oracle.
struct Scenario {
    name: String,
    renderer: String,
    tree: String,
    width: usize,
    height: usize,
    steps: Vec<Step>,
    frames: Vec<String>,
    /// The layout scenarios' tree recipe, absent for the older families.
    layout: Option<(LayoutTree, LayoutOptions)>,
    /// The layout scenarios' own step list, which can carry input-only and scheduled frames.
    layout_steps: Option<Vec<OracleStep>>,
}

/// Steps are re-derived here from the scenario name, because the older scenarios record the
/// resulting streams rather than the recipe. Keep this in sync with tools/suites/render.mjs.
fn steps_for(name: &str) -> Vec<Step> {
    if name.contains("differential") {
        vec![
            Step::Nothing,
            Step::Nothing,
            Step::SetLines(vec!["first".into(), "second".into()]),
            Step::SetLines(vec![
                "first".into(),
                "second".into(),
                "third".into(),
                "fourth".into(),
            ]),
            Step::SetLines(vec!["only".into()]),
            Step::SetLines(vec![]),
        ]
    } else if name.contains("resize") {
        vec![
            Step::Nothing,
            Step::Resize(20, 12),
            Step::Resize(60, 20),
            Step::Resize(60, 8),
        ]
    } else if name.contains("input") {
        vec![
            Step::Nothing,
            Step::Input("x".into()),
            Step::Input("hello".into()),
        ]
    } else {
        vec![Step::Nothing]
    }
}

/// Read a layout scenario's tree recipe out of its fixture entry.
fn layout_tree(value: &Value) -> (LayoutTree, LayoutOptions) {
    let tree_options = &value["treeOptions"];
    let mut tree = LayoutTree {
        lines: tree_options["lines"].as_array().map(|lines| {
            lines
                .iter()
                .map(|line| line.as_str().expect("line").to_string())
                .collect()
        }),
        counting: tree_options["counting"].as_bool().unwrap_or(false),
        follow: match tree_options["follow"].as_str() {
            Some("end") => ScrollFollow::End,
            _ => ScrollFollow::None,
        },
        overscroll: match tree_options["overscroll"].as_str() {
            Some("contain") => ScrollOverscroll::Contain,
            _ => ScrollOverscroll::Chain,
        },
        scrollbar: match tree_options["scrollbar"].as_str() {
            Some("always") => ScrollViewScrollbar::Always,
            Some("auto") => ScrollViewScrollbar::Auto,
            _ => ScrollViewScrollbar::Hidden,
        },
        nested: tree_options["nested"].as_object().map(|nested| {
            let lines = |key: &str| {
                nested[key]
                    .as_array()
                    .map(|lines| {
                        lines
                            .iter()
                            .map(|line| line.as_str().expect("line").to_string())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            };
            NestedLayout {
                header: lines("header"),
                inner: lines("inner"),
                footer: lines("footer"),
                inner_basis: nested["innerBasis"].as_u64().unwrap_or(0) as usize,
            }
        }),
        kitty: tree_options["kitty"].as_object().map(|kitty| {
            (
                kitty["imageId"].as_u64().expect("image id"),
                kitty["columns"].as_u64().expect("columns") as usize,
                kitty["rows"].as_u64().expect("rows") as usize,
            )
        }),
        // The suite records the Kitty scenario with the capability pinned on, which the fixture's
        // `capabilities` field names; every other layout scenario runs with images off.
        kitty_capable: tree_options["capabilities"].as_str() == Some("kitty"),
    };
    if tree.kitty.is_none() {
        tree.kitty_capable = false;
    }

    let options_value = &value["options"];
    // `options.copyOnSelect` absent means the default (true), which is also what an explicit
    // `copyOnSelect: false` reads as `Some(false)` for; `None` therefore always means "default".
    let options = LayoutOptions {
        copy_on_select: options_value["copyOnSelect"].as_bool(),
        scroll_to_end_indicator: options_value["scrollToEndIndicatorLabel"]
            .as_str()
            .map(str::to_string),
    };
    (tree, options)
}

/// Read a layout scenario's step list, which names the kind of each step.
fn layout_steps(value: &Value) -> Vec<OracleStep> {
    value["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .map(|step| {
            let width = step["width"].as_u64().map(|value| value as usize);
            let height = step["height"].as_u64().map(|value| value as usize);
            let input = step["input"].as_str().map(str::to_string);
            let flash = step["flash"].as_str().map(str::to_string);
            match step["kind"].as_str() {
                Some("input-only") => OracleStep::InputOnly(input.expect("input")),
                Some("scheduled-frame") => OracleStep::ScheduledFrame,
                _ => match (width, height, input, flash) {
                    (_, _, _, Some(flash)) => OracleStep::Flash(flash),
                    (_, _, Some(input), None) => OracleStep::Input(input),
                    _ => OracleStep::Resize(width.unwrap_or(1), height.unwrap_or(1)),
                },
            }
        })
        .collect()
}

fn load() -> Vec<Scenario> {
    let data = fixture("render");
    data["scenarios"]
        .as_array()
        .expect("scenarios array")
        .iter()
        .map(|scenario| {
            let name = scenario["name"].as_str().expect("name").to_string();
            let frames = scenario["frames"]
                .as_array()
                .expect("frames")
                .iter()
                .map(|frame| frame.as_str().expect("frame").to_string())
                .collect();
            let is_layout = scenario["tree"].as_str() == Some("layout");
            let (layout, layout_steps) = if is_layout {
                (Some(layout_tree(scenario)), Some(layout_steps(scenario)))
            } else {
                (None, None)
            };
            Scenario {
                steps: steps_for(&name),
                name,
                renderer: scenario["renderer"].as_str().expect("renderer").to_string(),
                tree: scenario["tree"].as_str().expect("tree").to_string(),
                width: scenario["width"].as_u64().expect("width") as usize,
                height: scenario["height"].as_u64().expect("height") as usize,
                frames,
                layout,
                layout_steps,
            }
        })
        .collect()
}

#[test]
fn renderers_match_oracle_byte_for_byte() {
    let scenarios = load();
    assert!(!scenarios.is_empty(), "fixture has no scenarios");

    let mut mismatches = Vec::new();
    let mut checked = 0usize;

    for scenario in &scenarios {
        let actual = match (&scenario.layout, &scenario.layout_steps) {
            (Some((tree, options)), Some(steps)) => dpi_tui::render_oracle::replay_layout(
                tree,
                options,
                scenario.width,
                scenario.height,
                steps,
            ),
            _ => {
                let steps: Vec<OracleStep> = scenario.steps.iter().map(OracleStep::from).collect();
                dpi_tui::render_oracle::replay(
                    &scenario.renderer,
                    &scenario.tree,
                    scenario.width,
                    scenario.height,
                    &steps,
                )
            }
        };

        if actual.len() != scenario.frames.len() {
            mismatches.push(format!(
                "{}: expected {} frames, got {}",
                scenario.name,
                scenario.frames.len(),
                actual.len()
            ));
            continue;
        }

        for (index, (expected, got)) in scenario.frames.iter().zip(actual.iter()).enumerate() {
            checked += 1;
            if expected != got {
                mismatches.push(format!(
                    "{} frame {index}\n  expected {:?}\n  actual   {:?}",
                    scenario.name, expected, got
                ));
            }
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} frames differ across {} scenarios:\n{}",
        mismatches.len(),
        scenarios.len(),
        mismatches.join("\n\n")
    );
    assert!(checked > 0, "no frames were compared");
}
