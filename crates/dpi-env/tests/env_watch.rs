// `RemoteWatcher` over a scripted daemon, mirroring `packages/env/src/watch.ts`.
//
// Expectations come from `tests/fixtures/env_watch.json`, recorded from the original:
//
//   node tools/suites/env_watch.mjs crates/dpi-env/tests/fixtures/env_watch.json

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chord::context::background_context;
use dpi_env::connection::{Connection, ConnectionOptions};
use dpi_env::durable::types::{
    FileChange, FileWatcher, OnChange, WatchExclude, WatchMode, WatchTarget,
};
use dpi_env::watch::{RemoteWatchOptions, RemoteWatcher};
use serde_json::{Value, json};
use support::*;

fn remote_info_with_watch() -> Value {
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
        "features": ["process", "pty", "listFiles", "watch"],
    })
}

fn connection(harness: &Harness) -> Arc<Connection> {
    Arc::new(Connection::new(ConnectionOptions {
        command: harness.command.clone(),
        on_log: None,
    }))
}

fn targets() -> Vec<WatchTarget> {
    vec![
        WatchTarget {
            path: "/w".to_string(),
            recursive: true,
            exclude: WatchExclude {
                hidden: true,
                names: vec!["node_modules".to_string()],
            },
        },
        WatchTarget {
            path: "/w/file.txt".to_string(),
            recursive: false,
            exclude: WatchExclude {
                hidden: false,
                names: Vec::new(),
            },
        },
    ]
}

fn change_value(change: &FileChange) -> Value {
    match change {
        FileChange::Paths { paths } => json!({ "kind": "paths", "paths": paths }),
        FileChange::Overflow => json!({ "kind": "overflow" }),
        FileChange::Failed { error } => json!({
            "kind": "failed",
            "error": {
                "name": "FileError",
                "code": error.code.as_str(),
                "message": error.message,
            },
        }),
    }
}

fn changes_sink() -> (Arc<Mutex<Vec<Value>>>, OnChange) {
    let sink: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&sink);
    let on_change: OnChange = Arc::new(move |change: FileChange| {
        recorded.lock().unwrap().push(change_value(&change));
    });
    (sink, on_change)
}

/// The `watch` frames the fixture recorded, ids dropped: a reconnect starts a new daemon and the
/// connection keeps counting ids, which `env_connection` pins separately.
fn wire_without_ids(frames: &[Value]) -> Vec<Value> {
    frames
        .iter()
        .map(|frame| {
            let mut frame = frame.clone();
            frame.as_object_mut().unwrap().remove("id");
            frame
        })
        .collect()
}

async fn settle(harness: &Harness, expected_frames: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while harness.record.lock().unwrap().len() < expected_frames {
        if std::time::Instant::now() > deadline {
            panic!(
                "recorded {} frames, expected {expected_frames}",
                harness.record.lock().unwrap().len()
            );
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn frames_value(frames: &[Received]) -> Value {
    Value::Array(wire_without_ids(&wire_lengths(frames)))
}

#[tokio::test]
async fn watch_reports_ready_changes_and_overflow_in_order() {
    let fixture = fixture("env_watch.json");
    let expected = &fixture["ready_and_changes"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => {
            vec![result(received.id, remote_info_with_watch())]
        }
        REQUEST => vec![
            event(
                received.id,
                json!({ "kind": "ready", "mode": "polling" }),
                b"",
            ),
            event(
                received.id,
                json!({ "kind": "change", "mode": "polling", "paths": ["/w/a.txt"] }),
                b"",
            ),
            event(
                received.id,
                json!({ "kind": "change", "paths": ["/w/b.txt", "/w/c.txt"] }),
                b"",
            ),
            event(
                received.id,
                json!({ "kind": "change", "overflow": true }),
                b"",
            ),
            result(received.id, json!({})),
        ],
        _ => Vec::new(),
    });
    let (changes, on_change) = changes_sink();
    let watcher = RemoteWatcher::open(
        connection(&harness),
        targets(),
        on_change,
        RemoteWatchOptions {
            mode: Some(WatchMode::Polling),
            poll_interval_ms: Some(1000),
            max_directories: Some(5),
        },
    )
    .await
    .expect("open");
    assert_eq!(watcher.mode(), WatchMode::Polling);
    tokio::time::sleep(Duration::from_millis(150)).await;
    watcher.stop(&background_context()).await;

    assert_eq!(
        Value::Array(changes.lock().unwrap().clone()),
        expected["changes"]
    );
    assert_eq!(
        json!({ "mode": "polling" }),
        json!({ "mode": expected["modeAfterOpen"] })
    );
    settle(&harness, 2).await;
    assert_eq!(
        frames_value(&harness.record.lock().unwrap().clone()),
        Value::Array(wire_without_ids(
            expected["clientFrames"].as_array().unwrap()
        ))
    );
}

#[tokio::test]
async fn a_change_in_polling_mode_switches_the_reported_mode() {
    let fixture = fixture("env_watch.json");
    let expected = &fixture["change_switches_to_polling"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => {
            vec![result(received.id, remote_info_with_watch())]
        }
        REQUEST => vec![
            event(
                received.id,
                json!({ "kind": "ready", "mode": "native" }),
                b"",
            ),
            event(
                received.id,
                json!({ "kind": "change", "mode": "polling", "paths": ["/w/a"] }),
                b"",
            ),
            result(received.id, json!({})),
        ],
        _ => Vec::new(),
    });
    let (_, on_change) = changes_sink();
    let watcher = RemoteWatcher::open(
        connection(&harness),
        targets(),
        on_change,
        RemoteWatchOptions::default(),
    )
    .await
    .expect("open");
    tokio::time::sleep(Duration::from_millis(150)).await;
    let mode = watcher.mode();
    watcher.stop(&background_context()).await;

    let expected_mode = match expected["modeAfterEvents"].as_str() {
        Some("polling") => WatchMode::Polling,
        _ => WatchMode::Native,
    };
    assert_eq!(mode, expected_mode);
}

#[tokio::test]
async fn an_error_event_becomes_a_failed_change_and_ends_the_watch() {
    let fixture = fixture("env_watch.json");
    for (name, code) in [
        ("error_event", "permission_denied"),
        ("error_event_invalid", "EIO"),
    ] {
        let expected = &fixture[name];
        let message = if code == "permission_denied" {
            "denied"
        } else {
            "i/o"
        };
        let harness = scripted_daemon(Timing::default(), move |received| match received.type_ {
            REQUEST if received.json["op"] == "hello" => {
                vec![result(received.id, remote_info_with_watch())]
            }
            REQUEST => vec![
                event(
                    received.id,
                    json!({ "kind": "ready", "mode": "native" }),
                    b"",
                ),
                event(
                    received.id,
                    json!({ "kind": "error", "code": code, "message": message }),
                    b"",
                ),
                event(
                    received.id,
                    json!({ "kind": "change", "paths": ["/w/after"] }),
                    b"",
                ),
            ],
            _ => Vec::new(),
        });
        let (changes, on_change) = changes_sink();
        let watcher = RemoteWatcher::open(
            connection(&harness),
            targets(),
            on_change,
            RemoteWatchOptions::default(),
        )
        .await
        .expect("open");
        tokio::time::sleep(Duration::from_millis(150)).await;
        watcher.stop(&background_context()).await;
        assert_eq!(
            Value::Array(changes.lock().unwrap().clone()),
            expected["changes"],
            "{name}"
        );
    }
}

#[tokio::test]
async fn stop_cancels_the_watch_and_drops_later_changes() {
    let fixture = fixture("env_watch.json");
    let expected = &fixture["stop_cancels"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => {
            vec![result(received.id, remote_info_with_watch())]
        }
        REQUEST => vec![
            event(
                received.id,
                json!({ "kind": "ready", "mode": "native" }),
                b"",
            ),
            event(
                received.id,
                json!({ "kind": "change", "paths": ["/w/1"] }),
                b"",
            ),
        ],
        _ => Vec::new(),
    });
    let (changes, on_change) = changes_sink();
    let watcher = RemoteWatcher::open(
        connection(&harness),
        targets(),
        on_change,
        RemoteWatchOptions::default(),
    )
    .await
    .expect("open");
    tokio::time::sleep(Duration::from_millis(100)).await;
    watcher.stop(&background_context()).await;
    watcher.stop(&background_context()).await;

    assert_eq!(
        Value::Array(changes.lock().unwrap().clone()),
        expected["changes"]
    );
    settle(&harness, 3).await;
    let frames = harness.record.lock().unwrap().clone();
    let cancels: Vec<&Received> = frames
        .iter()
        .filter(|frame| frame.type_ == CANCEL)
        .collect();
    assert_eq!(cancels.len(), 1, "one cancel for the watch request");
    assert_eq!(cancels[0].json, json!({}));
    assert_eq!(
        frames_value(&frames),
        Value::Array(wire_without_ids(
            expected["clientFrames"].as_array().unwrap()
        ))
    );
}

#[tokio::test]
async fn a_lost_connection_is_retried_and_reports_overflow() {
    let fixture = fixture("env_watch.json");
    let expected = &fixture["reconnect_reports_overflow"];
    let watch_starts = Arc::new(Mutex::new(0usize));
    let starts = Arc::clone(&watch_starts);
    let harness = scripted_daemon(Timing::default(), move |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => {
            vec![result(received.id, remote_info_with_watch())]
        }
        REQUEST => {
            let mut count = starts.lock().unwrap();
            *count += 1;
            let first = *count == 1;
            let mut actions = vec![event(
                received.id,
                json!({ "kind": "ready", "mode": "native" }),
                b"",
            )];
            if first {
                // The first daemon dies with its watch request still open.
                actions.push(Action::Exit(1));
            }
            actions
        }
        _ => Vec::new(),
    });
    let (changes, on_change) = changes_sink();
    let watcher = RemoteWatcher::open(
        connection(&harness),
        targets(),
        on_change,
        RemoteWatchOptions::default(),
    )
    .await
    .expect("open");
    // `RECONNECT_FIRST_MS` is one second.
    tokio::time::sleep(Duration::from_millis(1600)).await;
    watcher.stop(&background_context()).await;

    assert_eq!(
        Value::Array(changes.lock().unwrap().clone()),
        expected["changes"]
    );
    settle(&harness, 4).await;
    assert_eq!(
        frames_value(&harness.record.lock().unwrap().clone()),
        Value::Array(wire_without_ids(
            expected["clientFrames"].as_array().unwrap()
        ))
    );
}
