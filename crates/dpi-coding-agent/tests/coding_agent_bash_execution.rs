// The live bash execution component: `!command` streaming into the transcript.
//
// The oracle in `tests/fixtures/coding_agent_bash_execution.json` was recorded by
// `tools/suites/coding_agent_bash_execution.mjs`, which drives the real
// `components/bash-execution.ts` through every state a `!command` reaches and records the frames it
// produced. Nothing here is a hand-written expectation: the comparison is on the exact bytes,
// ANSI sequences included, because the TUI repaints only the lines that changed.
//
// The remaining tests are behavioural, and cover what a frame alone cannot:
//
//   * chunks that do not align to lines keep their order and continue the open line;
//   * the running marker is the original's loader line, and it is gone once the command ends;
//   * exit 0 adds no status while a non-zero exit adds `(exit N)` in the error colour;
//   * Escape cancels the real child: the executor reports `cancelled` with no exit code, no chunk
//     arrives afterwards, and the component renders `(cancelled)`;
//   * the context truncation's limits are the bash tool's (2,000 lines, 50 KiB) and a larger output
//     shows the hidden count plus the truncation note.
//
// The component reads its key hints from the process-wide keybindings, as the original reads them
// from `getKeybindings()`, so each test that renders a running command installs the application's
// defaults first. They are thread-local, so parallel tests do not interfere.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use dpi_coding_agent::core::bash_executor::{BashExecutorOptions, execute_bash_with_operations};
use dpi_coding_agent::core::keybindings::{KeybindingsManager, NodePlatform, keybindings};
use dpi_coding_agent::core::tools::bash::create_local_bash_operations;
use dpi_coding_agent::modes::interactive::bash_mode::{
    BashCancellation, BashExecutionHost, cancelled_completion, is_bash_mode, parse,
};
use dpi_coding_agent::modes::interactive::components::bash_execution::{
    BashCompletion, BashExecution, BashStatus,
};
use dpi_coding_agent::modes::interactive::theme::theme::{Theme, default_theme};
use dpi_coding_agent::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncationOptions, TruncationResult, truncate_tail,
};
use dpi_tui::component::Component;
use serde_json::{Value, json};

/// The whole recorded corpus.
fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_bash_execution.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_bash_execution to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// Installs the application's keybinding defaults, which the component's `Running...` line reads.
fn install_keybindings() {
    let platform = match std::env::consts::OS {
        "macos" => NodePlatform::Darwin,
        "linux" => NodePlatform::Linux,
        "windows" => NodePlatform::Win32,
        _ => NodePlatform::Other,
    };
    let env = std::env::vars().collect();
    // An absent agent directory means no `keybindings.json`, so the defaults are what resolve.
    let bindings = KeybindingsManager::create(platform, &env, "/nonexistent-dpi-agent-dir");
    dpi_tui::keybindings::set_keybindings(std::rc::Rc::new(
        dpi_tui::keybindings::KeybindingsManager::new(
            keybindings(platform, &env),
            bindings.get_user_bindings(),
        ),
    ));
}

fn theme() -> Arc<Theme> {
    Arc::new(default_theme().clone())
}

/// A fixture recipe expanded the way `recipeChunks` in the generator expands it.
fn recipe_chunks(recipe: &Value) -> Vec<String> {
    let kind = recipe["kind"].as_str().expect("a recipe kind");
    match kind {
        "numbered_lines" => {
            let count = recipe["count"].as_u64().expect("a line count") as usize;
            let prefix = recipe["prefix"].as_str().expect("a line prefix");
            let lines = (0..count)
                .map(|index| format!("{prefix} {index}"))
                .collect::<Vec<_>>()
                .join("\n");
            vec![lines]
        }
        "repeat" => {
            let count = recipe["count"].as_u64().expect("a repeat count") as usize;
            let character = recipe["character"].as_str().expect("a character");
            vec![format!("{}\n", character.repeat(count))]
        }
        other => panic!("unknown recipe {other}"),
    }
}

/// The chunks one case feeds the component.
fn case_chunks(case: &Value) -> Vec<String> {
    match case.get("recipe") {
        Some(recipe) => recipe_chunks(recipe),
        None => case["chunks"]
            .as_array()
            .expect("a chunk list")
            .iter()
            .map(|chunk| chunk.as_str().expect("a chunk").to_owned())
            .collect(),
    }
}

/// The completion a case records, rebuilt as the port's type.
fn case_completion(case: &Value) -> Option<BashCompletion> {
    let complete = case.get("complete")?.as_object()?;
    let truncation = complete
        .get("truncation")
        .map(|truncation| TruncationResult {
            truncated: truncation["truncated"].as_bool().unwrap_or(false),
            content: truncation["content"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            ..truncate_tail("", TruncationOptions::default())
        });
    Some(BashCompletion {
        exit_code: complete
            .get("exitCode")
            .and_then(Value::as_i64)
            .map(|code| code as i32),
        cancelled: complete
            .get("cancelled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        truncation,
        full_output_path: complete
            .get("fullOutputPath")
            .and_then(Value::as_str)
            .map(str::to_owned),
        full_output_error: complete
            .get("fullOutputError")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// A component built and driven from one fixture case.
fn replay(case: &Value) -> BashExecution {
    install_keybindings();
    let mut execution = BashExecution::new(
        case["command"].as_str().expect("a command"),
        theme(),
        None,
        case["exclude_from_context"]
            .as_bool()
            .expect("an exclusion flag"),
        case["output_pad"].as_u64().expect("a padding") as usize,
    );
    execution.set_expanded(case["expanded"].as_bool().expect("an expansion flag"));
    for chunk in case_chunks(case) {
        execution.append_output(&chunk);
    }
    if let Some(completion) = case_completion(case) {
        execution.set_complete(completion);
    }
    execution
}

#[test]
fn every_recorded_frame_matches_the_original() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().expect("recorded cases");
    assert!(!cases.is_empty(), "the fixture records no cases");

    for case in cases {
        let name = case["name"].as_str().expect("a case name");
        let execution = replay(case);
        let frames = case["frames"].as_object().expect("recorded frames");
        assert_eq!(frames.len(), 1, "{name}: one frame per case");
        for (stage, frame) in frames {
            let expected: Vec<String> = serde_json::from_value(frame.clone()).expect("a frame");
            let width = case["width"].as_u64().expect("a width") as usize;
            assert_eq!(execution.render(width), expected, "{name} / {stage}");
        }
        if let Some(output) = case.get("output") {
            assert_eq!(
                execution.output(),
                output.as_str().expect("the recorded output"),
                "{name}: the raw output the transcript message carries"
            );
        }
    }
}

#[test]
fn chunks_arrive_in_order_while_running() {
    install_keybindings();
    let mut execution = BashExecution::new("printf 'a\\r\\nb'", theme(), None, false, 1);
    execution.append_output("par");
    execution.append_output("tial line\nsecond ");
    execution.append_output("line\n\x1b[31mred\x1b[39m\n");
    execution.append_output("10%\r20%");

    // The first piece continues the open line; later pieces start new ones; ANSI is stripped and a
    // carriage return is a line break.
    assert_eq!(
        execution.output(),
        "partial line\nsecond line\nred\n10%\n20%"
    );
    assert_eq!(execution.status(), BashStatus::Running);

    // While it runs, the last lines are shown in `muted` under the header, in arrival order.
    let rendered = execution.render(60).join("\n");
    let plain = dpi_coding_agent::ansi::strip_ansi(&rendered);
    let second = plain.find("second line").expect("the second line");
    let red = plain.find("red").expect("the coloured line");
    let progress = plain.find("10%").expect("the last line");
    assert!(second < red && red < progress, "order is arrival order");
}

#[test]
fn the_running_marker_is_the_original_loader_line() {
    install_keybindings();
    let mut host = BashExecutionHost::new(theme(), 1);
    let component = host.start("echo hi", false, 0);
    let status = component
        .borrow_mut()
        .as_any_mut()
        .downcast_mut::<BashExecution>()
        .map(|execution| execution.status());
    let rendered = {
        let component = component.borrow();
        dpi_coding_agent::ansi::strip_ansi(&component.render(40).join("\n"))
    };
    assert_eq!(status, Some(BashStatus::Running));
    assert!(
        rendered.contains("⠋ Running... (escape to cancel)"),
        "got {rendered:?}"
    );

    host.complete(BashCompletion {
        exit_code: Some(0),
        ..BashCompletion::default()
    });
    let finished = host.take().expect("the finished component");
    let rendered = {
        let finished = finished.borrow();
        dpi_coding_agent::ansi::strip_ansi(&finished.render(40).join("\n"))
    };
    assert!(!rendered.contains("Running..."), "the loader stopped");
    assert!(!rendered.contains("(exit"), "a zero exit adds no status");
}

#[test]
fn zero_and_non_zero_exits_render_their_status() {
    install_keybindings();

    let mut success = BashExecution::new("echo done", theme(), None, false, 1);
    success.append_output("done\n");
    success.set_complete(BashCompletion {
        exit_code: Some(0),
        ..BashCompletion::default()
    });
    assert_eq!(success.status(), BashStatus::Complete);
    let rendered = dpi_coding_agent::ansi::strip_ansi(&success.render(40).join("\n"));
    assert!(rendered.contains("done"), "got {rendered:?}");
    assert!(!rendered.contains("(exit"), "got {rendered:?}");
    assert!(!rendered.contains("(cancelled)"), "got {rendered:?}");

    let mut failure = BashExecution::new("false", theme(), None, false, 1);
    failure.append_output("boom\n");
    failure.set_complete(BashCompletion {
        exit_code: Some(3),
        ..BashCompletion::default()
    });
    assert_eq!(failure.status(), BashStatus::Error);
    let rendered = dpi_coding_agent::ansi::strip_ansi(&failure.render(40).join("\n"));
    assert!(rendered.contains("(exit 3)"), "got {rendered:?}");
}

#[test]
fn escape_cancels_the_child_and_no_chunk_follows() {
    install_keybindings();

    let cancellation = BashCancellation::new();
    let operations = create_local_bash_operations(None);
    let (sender, receiver) = std::sync::mpsc::channel::<String>();

    // Escape arrives from another thread, as it does from the terminal's input loop.
    let escape = cancellation.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        escape.cancel();
    });

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let mut on_chunk = |chunk: &str| {
        let _ = sender.send(chunk.to_owned());
    };
    let result = runtime
        .block_on(execute_bash_with_operations(
            "for i in $(seq 1 200); do echo line $i; sleep 0.02; done",
            "/tmp",
            operations.as_ref(),
            BashExecutorOptions {
                on_chunk: Some(&mut on_chunk),
                signal: Some(cancellation.signal()),
            },
        ))
        .expect("an aborted command is a result, not an error");
    canceller.join().expect("the cancelling thread");
    assert!(result.cancelled, "the executor reports the cancellation");
    assert_eq!(result.exit_code, None, "a killed command has no exit code");

    let mut received: Vec<String> = Vec::new();
    while let Ok(chunk) = receiver.try_recv() {
        received.push(chunk);
    }

    // The pump stopped with the executor: nothing arrives after it returned.
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        receiver.try_recv().is_err(),
        "no chunk may arrive after the abort"
    );

    let text = received.concat();
    assert!(!text.contains("line 200"), "the child was killed: {text:?}");
    assert!(text.contains("line 1"), "it ran before the abort: {text:?}");

    // What the UI shows: the chunks received, then the aborted marker and no exit status.
    let mut host = BashExecutionHost::new(theme(), 1);
    host.start(
        "for i in $(seq 1 200); do echo line $i; sleep 0.02; done",
        false,
        0,
    );
    for chunk in &received {
        host.append_output(chunk);
    }
    host.complete(cancelled_completion());
    let finished = host.take().expect("the finished component");
    let status = finished
        .borrow_mut()
        .as_any_mut()
        .downcast_mut::<BashExecution>()
        .map(|execution| execution.status());
    let rendered = {
        let finished = finished.borrow();
        dpi_coding_agent::ansi::strip_ansi(&finished.render(60).join("\n"))
    };
    assert_eq!(status, Some(BashStatus::Cancelled));
    assert!(rendered.contains("(cancelled)"), "got {rendered:?}");
    assert!(!rendered.contains("(exit"), "got {rendered:?}");
}

#[test]
fn long_output_uses_the_bash_tools_truncation_limits() {
    install_keybindings();
    // The same limits the bash tool applies to what reaches the model.
    assert_eq!(DEFAULT_MAX_LINES, 2_000);
    assert_eq!(DEFAULT_MAX_BYTES, 51_200);

    // Over the line limit: the context truncation keeps the newest 2,000 lines, the preview shows
    // the last 20, and the status names the rest plus the truncation note.
    let mut execution = BashExecution::new("seq many", theme(), None, false, 1);
    let many = (0..DEFAULT_MAX_LINES + 10)
        .map(|index| format!("out {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    execution.append_output(&many);
    execution.set_complete(BashCompletion {
        exit_code: Some(0),
        ..BashCompletion::default()
    });
    let rendered = dpi_coding_agent::ansi::strip_ansi(&execution.render(60).join("\n"));
    assert!(
        rendered.contains("... 1980 more lines ("),
        "got {rendered:?}"
    );
    assert!(rendered.contains("Output truncated"), "got {rendered:?}");
    assert!(rendered.contains("out 2009"), "the newest line is kept");
    assert!(!rendered.contains("out 0\n"), "the oldest line is cut");

    // Over the byte limit on one line: the tail of the line is kept and marked partial.
    let mut execution = BashExecution::new("head -c big", theme(), None, false, 1);
    execution.append_output(&format!("{}\n", "x".repeat(DEFAULT_MAX_BYTES + 100)));
    execution.set_complete(BashCompletion {
        exit_code: Some(0),
        ..BashCompletion::default()
    });
    let rendered = dpi_coding_agent::ansi::strip_ansi(&execution.render(60).join("\n"));
    // One logical line is all there is, so there is no hidden-line count; the note is the only
    // status. The wrapped preview's last line is shorter than the viewport, which is the tail cut.
    assert!(rendered.contains("Output truncated"), "got {rendered:?}");
    assert!(!rendered.contains("more lines"), "got {rendered:?}");
    let last_kept = rendered
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('x'))
        .expect("the wrapped line is shown");
    assert!(
        last_kept.trim_end().len() < 60,
        "the byte cut leaves a partial last row: {last_kept:?}"
    );
}

#[test]
fn an_interrupted_command_reports_cancelled_over_its_exit_code() {
    install_keybindings();
    // A killed shell usually still reports 128 + the signal; cancelled is the useful state.
    let mut execution = BashExecution::new("sleep 90", theme(), None, false, 1);
    execution.append_output("starting\n");
    execution.set_complete(BashCompletion {
        exit_code: Some(130),
        cancelled: true,
        ..BashCompletion::default()
    });
    assert_eq!(execution.status(), BashStatus::Cancelled);
    let rendered = dpi_coding_agent::ansi::strip_ansi(&execution.render(40).join("\n"));
    assert!(rendered.contains("(cancelled)"), "got {rendered:?}");
    assert!(!rendered.contains("(exit 130)"), "got {rendered:?}");
}

#[test]
fn the_bash_forms_are_parsed_and_bordered_as_the_original_does() {
    install_keybindings();
    assert!(is_bash_mode("!ls"));
    assert_eq!(parse("!ls -la"), Some(("ls -la".to_owned(), false)));
    assert_eq!(parse("!!ls -la"), Some(("ls -la".to_owned(), true)));
    assert_eq!(parse("!"), None);

    // `!!` output is out of the model's context, and `dim` is the only cue in the frame.
    let mut included = BashExecution::new("echo hi", theme(), None, false, 1);
    let mut excluded = BashExecution::new("echo hi", theme(), None, true, 1);
    included.append_output("hi\n");
    excluded.append_output("hi\n");
    included.set_complete(BashCompletion {
        exit_code: Some(0),
        ..BashCompletion::default()
    });
    excluded.set_complete(BashCompletion {
        exit_code: Some(0),
        ..BashCompletion::default()
    });
    let included = included.render(40).join("\n");
    let excluded = excluded.render(40).join("\n");
    let theme = default_theme();
    assert_ne!(included, excluded, "the dim variant paints differently");
    assert!(
        excluded.contains(theme.fg_ansi("dim").expect("the dim token has a colour")),
        "the border and header use the dim token: {excluded:?}"
    );
    assert!(
        included.contains(theme.fg_ansi("bashMode").expect("bashMode has a colour")),
        "an included command keeps the bashMode token: {included:?}"
    );
}

#[test]
fn the_fixture_covers_every_state_a_command_reaches() {
    assert_eq!(
        json!(case_names()),
        json!([
            "running",
            "streamed",
            "success",
            "error",
            "cancelled",
            "excluded",
            "collapsed",
            "expanded",
            "truncated_lines",
            "truncated_bytes",
            "reported_truncation",
            "missing_full_output",
        ])
    );
}

/// The case names the fixture records, so a state that stopped being recorded is noticed.
fn case_names() -> Vec<String> {
    fixture()["cases"]
        .as_array()
        .expect("recorded cases")
        .iter()
        .map(|case| case["name"].as_str().expect("a case name").to_owned())
        .collect()
}
