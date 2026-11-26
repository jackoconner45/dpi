// End-to-end differential test: the exact bytes each renderer writes for scripted scenarios.
//
// Every expected stream in the fixture was recorded from the original TypeScript renderer driven by
// the same script, so a failure means the port emits a different byte stream - which is the whole
// requirement, because the renderer's next frame depends on the previous bytes.
//
// Both renderer families are covered: the suite starts each renderer before recording (the
// fullscreen one paints only between `start` and `stop`), so the `alt-*` scenarios compare the real
// viewport paint loop - absolute cursor addressing, per-row repaint, and full redraws on resize - not
// an empty stream.

use pi_tui::render_oracle::OracleStep;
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
}

/// Steps are re-derived here from the scenario name, because the fixture records the resulting
/// streams rather than the recipe. Keep this in sync with tools/suites/render.mjs.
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
            Scenario {
                steps: steps_for(&name),
                name,
                renderer: scenario["renderer"].as_str().expect("renderer").to_string(),
                tree: scenario["tree"].as_str().expect("tree").to_string(),
                width: scenario["width"].as_u64().expect("width") as usize,
                height: scenario["height"].as_u64().expect("height") as usize,
                frames,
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
        let steps: Vec<OracleStep> = scenario.steps.iter().map(OracleStep::from).collect();
        let actual = pi_tui::render_oracle::replay(
            &scenario.renderer,
            &scenario.tree,
            scenario.width,
            scenario.height,
            &steps,
        );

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
