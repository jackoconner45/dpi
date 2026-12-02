// `openProcess`/`RemoteProcess` and `openTerminal`/`RemoteTerminal` over a scripted daemon,
// mirroring `packages/env/src/process.ts` and `packages/env/src/terminal.ts`.
//
// Expectations come from `tests/fixtures/env_process_terminal.json`, recorded from the original:
//
//   node tools/suites/env_process_terminal.mjs crates/dpi-env/tests/fixtures/env_process_terminal.json

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use dpi_env::connection::{Connection, ConnectionOptions, RemoteError};
use dpi_env::process::{ProcessOptions, open_process};
use dpi_env::terminal::{TerminalOptions, open_terminal};
use serde_json::{Value, json};
use support::*;

fn info() -> Value {
    remote_info()
}

fn connection(harness: &Harness) -> Arc<Connection> {
    Arc::new(Connection::new(ConnectionOptions {
        command: harness.command.clone(),
        on_log: None,
    }))
}

fn error_value(error: &RemoteError) -> Value {
    json!({
        "name": "RemoteError",
        "code": error.code,
        "message": error.message,
    })
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

async fn settle(harness: &Harness, expected: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while harness.record.lock().unwrap().len() < expected {
        if std::time::Instant::now() > deadline {
            panic!(
                "recorded {} frames, expected {expected}",
                harness.record.lock().unwrap().len()
            );
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn frames_value(frames: &[Received]) -> Value {
    Value::Array(wire_lengths(frames))
}

#[tokio::test]
async fn process_started_output_writes_and_exit_code() {
    let fixture = fixture("env_process_terminal.json");
    let expected = &fixture["process_roundtrip"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, info())],
        REQUEST if received.json["op"] == "process" => vec![
            event(received.id, json!({ "kind": "started", "pid": 5150 }), b""),
            event(
                received.id,
                json!({ "kind": "output", "stream": "stdout" }),
                b"one",
            ),
            event(
                received.id,
                json!({ "kind": "output", "stream": "stderr" }),
                b"two",
            ),
            event(received.id, json!({ "kind": "output" }), b"three"),
            result(received.id, json!({ "exitCode": 7 })),
        ],
        REQUEST => vec![result(received.id, json!({}))],
        _ => Vec::new(),
    });
    let stdout: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let stderr: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let out = Arc::clone(&stdout);
    let errs = Arc::clone(&stderr);
    let process = open_process(
        connection(&harness),
        ProcessOptions {
            cwd: "/work".to_string(),
            argv: vec!["cat".to_string()],
            env: Some([("A".to_string(), "b".to_string())].into_iter().collect()),
            inherit_env: Some(false),
            on_stdout: Arc::new(move |bytes: Vec<u8>| out.lock().unwrap().push(json!(b64(&bytes)))),
            on_stderr: Some(Arc::new(move |bytes: Vec<u8>| {
                errs.lock().unwrap().push(json!(b64(&bytes)))
            })),
        },
    )
    .await
    .ok()
    .unwrap_or_else(|| panic!("the process starts"));

    assert_eq!(Value::from(process.pid), expected["pid"]);
    process.write_str("hi");
    // `WRITE_CHUNK` is 1 MiB, so 1 MiB + 3 bytes is two `processWrite` requests.
    process.write(&vec![9u8; 1024 * 1024 + 3]);
    process.close_stdin();
    let exit_code = process.exited().await.expect("exited");
    assert_eq!(Value::from(exit_code), expected["exitCode"]);
    assert_eq!(
        Value::Array(stdout.lock().unwrap().clone()),
        expected["stdout"]
    );
    assert_eq!(
        Value::Array(stderr.lock().unwrap().clone()),
        expected["stderr"]
    );

    settle(&harness, expected["clientFrames"].as_array().unwrap().len()).await;
    assert_eq!(
        frames_value(&harness.record.lock().unwrap().clone()),
        expected["clientFrames"]
    );
}

#[tokio::test]
async fn a_daemon_without_the_process_feature_refuses_to_open_one() {
    let fixture = fixture("env_process_terminal.json");
    let expected = &fixture["process_unsupported"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST => vec![result(
            received.id,
            json!({
                "protocol": 1,
                "version": "0.0.0-oracle",
                "os": "linux",
                "arch": "x86_64",
                "home": "/home/oracle",
                "tmpdir": "/tmp",
                "separator": "/",
                "cwd": "/work",
                "driveCwds": {},
                "pid": 4242,
                "features": ["pty"],
            }),
        )],
        _ => Vec::new(),
    });
    let error = open_process(
        connection(&harness),
        ProcessOptions {
            cwd: "/work".to_string(),
            argv: vec!["true".to_string()],
            env: None,
            inherit_env: None,
            on_stdout: Arc::new(|_bytes: Vec<u8>| {}),
            on_stderr: None,
        },
    )
    .await
    .err()
    .expect("not supported");
    assert_eq!(error_value(&error), expected["error"]);
    settle(&harness, expected["clientFrames"].as_array().unwrap().len()).await;
    assert_eq!(
        frames_value(&harness.record.lock().unwrap().clone()),
        expected["clientFrames"]
    );
}

#[tokio::test]
async fn a_process_that_fails_to_start_rejects_the_open() {
    let fixture = fixture("env_process_terminal.json");
    let expected = &fixture["process_start_failure"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, info())],
        REQUEST => vec![error(
            received.id,
            json!({ "code": "ENOENT", "message": "no such program" }),
        )],
        _ => Vec::new(),
    });
    let error = open_process(
        connection(&harness),
        ProcessOptions {
            cwd: "/work".to_string(),
            argv: vec!["missing".to_string()],
            env: None,
            inherit_env: None,
            on_stdout: Arc::new(|_bytes: Vec<u8>| {}),
            on_stderr: None,
        },
    )
    .await
    .err()
    .expect("start failed");
    assert_eq!(error_value(&error), expected["error"]);
    settle(&harness, expected["clientFrames"].as_array().unwrap().len()).await;
    assert_eq!(
        frames_value(&harness.record.lock().unwrap().clone()),
        expected["clientFrames"]
    );
}

#[tokio::test]
async fn closing_a_process_aborts_it() {
    let fixture = fixture("env_process_terminal.json");
    let expected = &fixture["process_close"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, info())],
        REQUEST if received.json["op"] == "process" => {
            vec![event(
                received.id,
                json!({ "kind": "started", "pid": 42 }),
                b"",
            )]
        }
        _ => Vec::new(),
    });
    let Ok(process) = open_process(
        connection(&harness),
        ProcessOptions {
            cwd: "/work".to_string(),
            argv: vec!["sleep".to_string(), "5".to_string()],
            env: None,
            inherit_env: None,
            on_stdout: Arc::new(|_bytes: Vec<u8>| {}),
            on_stderr: None,
        },
    )
    .await
    else {
        panic!("the process starts");
    };
    process.close();
    let error = process.exited().await.expect_err("aborted");
    assert_eq!(error_value(&error), expected["exited"]);
    settle(&harness, expected["clientFrames"].as_array().unwrap().len()).await;
    assert_eq!(
        frames_value(&harness.record.lock().unwrap().clone()),
        expected["clientFrames"]
    );
}

#[tokio::test]
async fn terminal_output_writes_resize_foreground_and_exit_code() {
    let fixture = fixture("env_process_terminal.json");
    let expected = &fixture["terminal_roundtrip"];
    let foreground_calls = Arc::new(Mutex::new(0usize));
    let calls = Arc::clone(&foreground_calls);
    let harness = scripted_daemon(Timing::default(), move |received| {
        match (received.type_, received.json["op"].as_str()) {
            (REQUEST, Some("hello")) => vec![result(received.id, info())],
            (REQUEST, Some("pty")) => vec![
                event(received.id, json!({ "kind": "started", "pid": 6001 }), b""),
                event(received.id, json!({ "kind": "output" }), b"\x1b[2J"),
                result(received.id, json!({ "exitCode": 0 })),
            ],
            (REQUEST, Some("ptyForeground")) => {
                let mut count = calls.lock().unwrap();
                *count += 1;
                let body = match *count {
                    1 => json!({ "foreground": { "pid": 6002, "name": "vim" } }),
                    2 => json!({ "foreground": { "pid": 6003, "name": null } }),
                    _ => json!({ "foreground": null }),
                };
                vec![result(received.id, body)]
            }
            (REQUEST, _) => vec![result(received.id, json!({}))],
            _ => Vec::new(),
        }
    });
    let data: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&data);
    let terminal = open_terminal(
        connection(&harness),
        TerminalOptions {
            cwd: "/work".to_string(),
            argv: Some(vec!["bash".to_string()]),
            env: Some(
                [("TERM".to_string(), "xterm-256color".to_string())]
                    .into_iter()
                    .collect(),
            ),
            inherit_env: Some(true),
            cols: 80,
            rows: 24,
            on_data: Arc::new(move |bytes: Vec<u8>| sink.lock().unwrap().push(json!(b64(&bytes)))),
        },
    )
    .await
    .expect("open");

    assert_eq!(Value::from(terminal.pid), expected["pid"]);
    terminal.write_str("ls\r");
    terminal.write(&vec![1u8; 1024 * 1024 + 2]);
    terminal.resize(120, 40);
    let named = terminal.foreground().await.expect("foreground");
    let unnamed = terminal.foreground().await.expect("foreground");
    let none = terminal.foreground().await.expect("foreground");
    let exit_code = terminal.exited().await.expect("exited");

    assert_eq!(Value::Array(data.lock().unwrap().clone()), expected["data"]);
    assert_eq!(
        json!({ "pid": named.as_ref().unwrap().pid, "name": named.as_ref().unwrap().name }),
        expected["named"]
    );
    assert_eq!(
        json!({ "pid": unnamed.as_ref().unwrap().pid }),
        expected["unnamed"]
    );
    assert!(none.is_none());
    assert_eq!(Value::from(exit_code), expected["exitCode"]);

    settle(&harness, expected["clientFrames"].as_array().unwrap().len()).await;
    assert_eq!(
        frames_value(&harness.record.lock().unwrap().clone()),
        expected["clientFrames"]
    );
}

#[tokio::test]
async fn a_terminal_without_argv_leaves_the_shell_to_the_daemon() {
    let fixture = fixture("env_process_terminal.json");
    let expected = &fixture["terminal_default_shell"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, info())],
        REQUEST if received.json["op"] == "pty" => vec![
            event(received.id, json!({ "kind": "started", "pid": 7001 }), b""),
            result(received.id, json!({ "exitCode": 0 })),
        ],
        _ => Vec::new(),
    });
    let terminal = open_terminal(
        connection(&harness),
        TerminalOptions {
            cwd: "/work".to_string(),
            argv: None,
            env: None,
            inherit_env: None,
            cols: 100,
            rows: 30,
            on_data: Arc::new(|_bytes: Vec<u8>| {}),
        },
    )
    .await
    .expect("open");
    assert_eq!(Value::from(terminal.pid), expected["pid"]);
    assert_eq!(
        Value::from(terminal.exited().await.expect("exited")),
        expected["exitCode"]
    );
    settle(&harness, expected["clientFrames"].as_array().unwrap().len()).await;
    assert_eq!(
        frames_value(&harness.record.lock().unwrap().clone()),
        expected["clientFrames"]
    );
}

#[tokio::test]
async fn closing_a_terminal_aborts_it() {
    let fixture = fixture("env_process_terminal.json");
    let expected = &fixture["terminal_close"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, info())],
        REQUEST if received.json["op"] == "pty" => {
            vec![event(
                received.id,
                json!({ "kind": "started", "pid": 8001 }),
                b"",
            )]
        }
        _ => Vec::new(),
    });
    let terminal = open_terminal(
        connection(&harness),
        TerminalOptions {
            cwd: "/work".to_string(),
            argv: Some(vec!["bash".to_string()]),
            env: None,
            inherit_env: None,
            cols: 80,
            rows: 24,
            on_data: Arc::new(|_bytes: Vec<u8>| {}),
        },
    )
    .await
    .expect("open");
    terminal.close();
    let error = terminal.exited().await.expect_err("aborted");
    assert_eq!(error_value(&error), expected["exited"]);
    settle(&harness, expected["clientFrames"].as_array().unwrap().len()).await;
    assert_eq!(
        frames_value(&harness.record.lock().unwrap().clone()),
        expected["clientFrames"]
    );
}
