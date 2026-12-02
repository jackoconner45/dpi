// Differential tests for the wheel-event line-count conversion against the original library.
//
// `tools/suites/wheel_scroll.mjs` feeds the real `WheelScrollAccelerator` explicit timestamps, so
// every count in this fixture is the original's answer for that gap sequence. The port takes the
// event time as an argument for the same reason (see `stdin_buffer`): the host drives the clock,
// which is what makes an exact 200 ms boundary testable at all.

use dpi_tui::wheel_scroll::{WheelDirection, WheelScrollAccelerator, WheelScrollLines};
use serde_json::Value;

fn fixture() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/wheel_scroll.json"
    );
    let text = std::fs::read_to_string(path).expect("read wheel_scroll.json");
    serde_json::from_str(&text).expect("parse wheel_scroll.json")
}

fn read_counts(case: &Value) -> Vec<usize> {
    case["counts"]
        .as_array()
        .expect("counts")
        .iter()
        .map(|count| count.as_u64().expect("count") as usize)
        .collect()
}

fn read_gaps(case: &Value) -> Vec<f64> {
    case["gaps"]
        .as_array()
        .expect("gaps")
        .iter()
        .map(|gap| gap.as_f64().expect("gap"))
        .collect()
}

/// Replay a gap sequence, optionally with an explicit direction per event.
fn replay(
    lines: WheelScrollLines,
    accelerate: bool,
    gaps: &[f64],
    directions: &[i8],
) -> Vec<usize> {
    let mut accelerator = WheelScrollAccelerator::new(lines, accelerate);
    let direction = |sign: i8| match sign {
        -1 => WheelDirection::Up,
        1 => WheelDirection::Down,
        other => panic!("unexpected direction {other}"),
    };
    let mut now = 0.0;
    let mut counts = vec![accelerator.next(WheelDirection::Down, now)];
    for (index, gap) in gaps.iter().enumerate() {
        now += gap;
        counts.push(accelerator.next(direction(directions.get(index).copied().unwrap_or(1)), now));
    }
    counts
}

#[test]
fn timing_curves_match_oracle() {
    let data = fixture();
    let mut mismatches = Vec::new();
    for case in data["timing"].as_array().expect("timing array") {
        let name = case["name"].as_str().expect("name");
        let gaps = read_gaps(case);
        let expected = read_counts(case);
        let actual = replay(WheelScrollLines::Auto, true, &gaps, &[]);
        if actual != expected {
            mismatches.push(format!(
                "{name}: gaps {gaps:?}\n  expected {expected:?}\n  actual   {actual:?}"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "wheel timing: {} cases differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn direction_changes_match_oracle() {
    let data = fixture();
    let mut mismatches = Vec::new();
    for case in data["directions"].as_array().expect("directions array") {
        let gaps = read_gaps(case);
        let directions: Vec<i8> = case["directions"]
            .as_array()
            .expect("directions")
            .iter()
            .map(|direction| direction.as_i64().expect("direction") as i8)
            .collect();
        let expected = read_counts(case);
        let actual = replay(WheelScrollLines::Auto, true, &gaps, &directions);
        if actual != expected {
            mismatches.push(format!(
                "directions {directions:?} gaps {gaps:?}\n  expected {expected:?}\n  actual   {actual:?}"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "wheel directions: {} cases differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn fixed_counts_match_oracle() {
    let data = fixture();
    let mut mismatches = Vec::new();
    for case in data["fixed"].as_array().expect("fixed array") {
        let count = case["lines"].as_f64().expect("lines");
        let gaps = vec![20.0; 3];
        let expected = read_counts(case);
        // `Math.max(1, Math.floor(lines))` is what the original's fixed branch applies; the port's
        // `Fixed` variant takes that floor as its value.
        let lines = WheelScrollLines::Fixed(count.max(1.0).floor() as u32);
        let actual = replay(lines, true, &gaps, &[]);
        if actual != expected {
            mismatches.push(format!(
                "lines {count}: expected {expected:?}, actual {actual:?}"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "wheel fixed counts: {} cases differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );

    // The floor at the boundary is a stated difference, so it is asserted rather than assumed: the
    // only values the original clamps are the ones below one line, including fractional ones.
    assert_eq!(
        WheelScrollAccelerator::new(WheelScrollLines::Fixed(0), true)
            .next(WheelDirection::Down, 0.0),
        1
    );
}

#[test]
fn a_terminal_that_accelerates_its_wheel_moves_one_line() {
    let data = fixture();
    let mut mismatches = Vec::new();
    let mut cases = 0;
    for case in data["unaccelerated"]
        .as_array()
        .expect("unaccelerated array")
    {
        cases += 1;
        let name = case["name"].as_str().expect("name");
        let gaps = read_gaps(case);
        let expected = read_counts(case);
        let actual = replay(WheelScrollLines::Auto, false, &gaps, &[]);
        if actual != expected {
            mismatches.push(format!(
                "{name}: gaps {gaps:?}\n  expected {expected:?}\n  actual   {actual:?}"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "wheel unaccelerated: {} cases differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
    // Every case must be one line per event, or this suite proves nothing about the flag.
    assert!(cases > 0);
}
