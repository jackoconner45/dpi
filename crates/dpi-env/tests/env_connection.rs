// `Connection` against a scripted daemon, mirroring `packages/env/src/connection.ts`.
//
// Every expectation comes from `tests/fixtures/env_connection.json`, recorded by running the original
// TypeScript against `tools/suites/env_daemon.mjs`:
//
//   node tools/suites/env_connection.mjs crates/dpi-env/tests/fixtures/env_connection.json
//
// The inputs (the daemon's scripted answers, the requests) are restated here; only the outputs are
// read from the fixture.

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use dpi_env::cancellation::CancellationController;
use dpi_env::connection::frame;
use dpi_env::connection::{
    CommandSource, Connection, ConnectionOptions, RemoteError, RemoteInfo, Reply, RequestOptions,
};
use serde_json::{Value, json};
use support::*;

fn options(command: CommandSource) -> ConnectionOptions {
    ConnectionOptions {
        command,
        on_log: None,
    }
}

fn logged(command: CommandSource, logs: &Arc<Mutex<Vec<String>>>) -> ConnectionOptions {
    let logs = Arc::clone(logs);
    ConnectionOptions {
        command,
        on_log: Some(Arc::new(move |text| logs.lock().unwrap().push(text))),
    }
}

/// `RemoteInfo` as `hello` reported it, for comparison with the fixture.
fn info_value(info: &RemoteInfo) -> Value {
    json!({
        "protocol": info.protocol,
        "version": info.version,
        "os": info.os,
        "arch": info.arch,
        "home": info.home,
        "tmpdir": info.tmpdir,
        "separator": info.separator,
        "cwd": info.cwd,
        "driveCwds": info.drive_cwds,
        "pid": info.pid,
        "features": info.features,
    })
}

fn reply_value(reply: &Reply) -> Value {
    json!({
        "json": reply.json,
        "payloadBase64": base64::engine::general_purpose::STANDARD.encode(&reply.payload),
        "session": reply.session,
    })
}

/// Check a `RemoteError` against the fixture's `{name, message, code, path?, fields}` shape.
fn assert_error(error: &RemoteError, expected: &Value) {
    assert_eq!(expected["name"], "RemoteError", "{expected}");
    assert_eq!(error.message, expected["message"].as_str().unwrap());
    assert_eq!(error.code, expected["code"].as_str().unwrap());
    assert_eq!(
        error.path.as_deref(),
        expected.get("path").and_then(Value::as_str)
    );
    assert_eq!(error.fields, expected["fields"]);
}

fn assert_frames(actual: &[Received], expected: &Value) {
    assert_eq!(Value::Array(wire(actual)), *expected);
}

#[tokio::test]
async fn handshake_request_envelope_and_session_ids_match_the_original() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["handshake"];
    let harness = scripted_daemon(
        Timing {
            sync_noise: Some("login banner\nbash: no job control\n"),
            ..Timing::default()
        },
        |received| match received.type_ {
            REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
            REQUEST => vec![result(received.id, json!({}))],
            _ => Vec::new(),
        },
    );
    let logs = Arc::new(Mutex::new(Vec::new()));
    let connection = Connection::new(logged(harness.command, &logs));

    let info = connection.info(None).await.expect("hello");
    let session = connection.session().await.expect("session");
    let reply = connection
        .request(
            "exec",
            serde_json::from_value(json!({
                "command": "echo hi",
                "cwd": "/work",
                "env": { "A": "b" },
                "inheritEnv": true,
            }))
            .unwrap(),
            RequestOptions::default(),
        )
        .await
        .expect("exec");
    connection.close();

    assert_eq!(info_value(&info), expected["info"]);
    assert_eq!(Value::from(session), expected["session"]);
    assert_eq!(reply_value(&reply), expected["reply"]);
    assert_eq!(
        Value::Array(
            logs.lock()
                .unwrap()
                .iter()
                .map(|line| json!(line))
                .collect()
        ),
        expected["logs"]
    );
    let frames = wait_for_frames(&harness.record, 2).await;
    assert_frames(&frames, &expected["clientFrames"]);
}

#[tokio::test]
async fn startup_noise_before_the_sync_line_is_logged_not_parsed() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["sync_noise"];
    let harness = scripted_daemon(
        Timing {
            sync_noise: Some("motd line\n"),
            ..Timing::default()
        },
        |received| match received.type_ {
            REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
            REQUEST => vec![result(received.id, json!({}))],
            _ => Vec::new(),
        },
    );
    let logs = Arc::new(Mutex::new(Vec::new()));
    let connection = Connection::new(logged(harness.command, &logs));
    connection.info(None).await.expect("hello");
    let reply = connection
        .request("noop", Default::default(), RequestOptions::default())
        .await
        .expect("noop");
    connection.close();

    assert_eq!(reply_value(&reply), expected["reply"]);
    assert_eq!(
        Value::Array(
            logs.lock()
                .unwrap()
                .iter()
                .map(|line| json!(line))
                .collect()
        ),
        expected["logs"]
    );
    let frames = wait_for_frames(&harness.record, 2).await;
    assert_frames(&frames, &expected["clientFrames"]);
}

#[tokio::test]
async fn frames_written_one_byte_at_a_time_are_reassembled() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["split_reads"];
    let harness = scripted_daemon(
        Timing {
            chunk: 1,
            chunk_delay: Duration::from_millis(1),
            ..Timing::default()
        },
        |received| match received.type_ {
            REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
            REQUEST => vec![
                event(
                    received.id,
                    json!({ "kind": "output", "stream": "stdout" }),
                    b"one\n",
                ),
                event(
                    received.id,
                    json!({ "kind": "output", "stream": "stderr" }),
                    b"two\n",
                ),
                result(received.id, json!({ "exitCode": 0 })),
            ],
            _ => Vec::new(),
        },
    );
    let connection = Connection::new(options(harness.command));
    connection.info(None).await.expect("hello");
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let reply = connection
        .request(
            "exec",
            serde_json::from_value(json!({
                "command": "x",
                "cwd": "/work",
                "env": {},
                "inheritEnv": true,
            }))
            .unwrap(),
            RequestOptions {
                on_event: Some(Box::new(move |json, payload| {
                    sink.lock().unwrap().push(json!({
                        "json": json,
                        "payloadBase64": base64::engine::general_purpose::STANDARD.encode(&payload),
                    }));
                })),
                ..RequestOptions::default()
            },
        )
        .await
        .expect("exec");
    connection.close();

    assert_eq!(
        Value::Array(events.lock().unwrap().clone()),
        expected["events"]
    );
    assert_eq!(reply_value(&reply), expected["reply"]);
    let frames = wait_for_frames(&harness.record, 2).await;
    assert_frames(&frames, &expected["clientFrames"]);
}

#[tokio::test]
async fn replies_and_events_are_matched_by_request_id() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["out_of_order_replies"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
        REQUEST if received.json["op"] == "slow" => Vec::new(),
        REQUEST if received.json["op"] == "eventOnly" => vec![
            event(
                received.id,
                json!({ "kind": "output", "stream": "stdout" }),
                b"e",
            ),
            result(received.id, json!({ "exitCode": 0 })),
        ],
        REQUEST if received.json["op"] == "fast" => {
            vec![result(received.id, json!({ "which": "fast" }))]
        }
        _ => Vec::new(),
    });
    let connection = Arc::new(Connection::new(options(harness.command)));
    connection.info(None).await.expect("hello");

    let slow = connection.request("slow", Default::default(), RequestOptions::default());
    tokio::pin!(slow);
    tokio::select! {
        answered = &mut slow => panic!("the unanswered request settled: {answered:?}"),
        _ = tokio::time::sleep(Duration::from_millis(20)) => {}
    }
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    connection
        .request(
            "eventOnly",
            Default::default(),
            RequestOptions {
                on_event: Some(Box::new(move |json, _payload| {
                    sink.lock().unwrap().push(json);
                })),
                ..RequestOptions::default()
            },
        )
        .await
        .expect("eventOnly");
    let fast = connection
        .request("fast", Default::default(), RequestOptions::default())
        .await
        .expect("fast");

    assert_eq!(reply_value(&fast), expected["fast"]);
    assert_eq!(
        Value::Array(events.lock().unwrap().clone()),
        expected["events"]
    );
    // The unanswered request is still pending: it only settles when the connection closes.
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut slow)
            .await
            .is_err(),
        "the unanswered request stays pending"
    );
    connection.close();

    // Every request carried its own id, in allocation order.
    let frames = harness.record.lock().unwrap().clone();
    let ids: Vec<Value> = frames.iter().map(|frame| json!(frame.id)).collect();
    let expected_ids: Vec<Value> = expected["clientFrames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|frame| frame["id"].clone())
        .collect();
    assert_eq!(ids, expected_ids);
}

#[tokio::test]
async fn error_frames_become_remote_errors_with_their_fields() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["error_mapping"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
        REQUEST => {
            let op = received.json["op"].as_str().unwrap_or_default();
            let body = match op {
                "withPath" => json!({ "code": "ENOENT", "message": "no such file", "path": "/x" }),
                "noCode" => json!({ "message": "plain failure" }),
                "noMessage" => json!({ "code": "EACCES" }),
                _ => json!({ "code": "aborted", "message": "aborted", "spillPath": "/s" }),
            };
            vec![error(received.id, body)]
        }
        _ => Vec::new(),
    });
    let connection = Connection::new(options(harness.command));
    connection.info(None).await.expect("hello");

    for op in ["withPath", "noCode", "noMessage", "withExtras"] {
        let error = connection
            .request(op, Default::default(), RequestOptions::default())
            .await
            .expect_err(op);
        assert_error(&error, &expected[op]);
    }
    connection.close();
}

#[tokio::test]
async fn a_daemon_that_exits_before_hello_reports_its_code_and_stderr() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["exit_before_ready"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST => vec![Action::Stderr("boom\n".to_string()), Action::Exit(3)],
        _ => Vec::new(),
    });
    let logs = Arc::new(Mutex::new(Vec::new()));
    let connection = Connection::new(logged(harness.command, &logs));
    let error = connection.info(None).await.expect_err("start fails");
    assert_error(&error, expected);
    assert_eq!(
        Value::Array(
            logs.lock()
                .unwrap()
                .iter()
                .map(|line| json!(line))
                .collect()
        ),
        expected["logs"]
    );
    let frames = wait_for_frames(&harness.record, 1).await;
    assert_frames(&frames, &expected["clientFrames"]);
}

#[tokio::test]
async fn stderr_shown_in_a_startup_error_drops_terminal_escapes_and_blank_lines() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["exit_with_terminal_escapes"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST => vec![
            Action::Stderr("\u{1b}[31mred\u{1b}[0m\r\nsecond\tline\r\n\u{7}\n\n".to_string()),
            Action::Exit(2),
        ],
        _ => Vec::new(),
    });
    let connection = Connection::new(options(harness.command));
    let error = connection.info(None).await.expect_err("start fails");
    assert_error(&error, expected);
}

#[tokio::test]
async fn an_unsupported_protocol_fails_the_start_as_lost() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["protocol_mismatch"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST => vec![result(
            received.id,
            json!({ "protocol": 2, "version": "0.0.0-oracle", "os": "linux", "arch": "x86_64" }),
        )],
        _ => Vec::new(),
    });
    let connection = Connection::new(options(harness.command));
    let error = connection.info(None).await.expect_err("start fails");
    assert_error(&error, expected);
    assert!(dpi_env::is_connection_lost(&error));
}

#[tokio::test]
async fn corrupt_frames_end_the_connection_as_lost() {
    let fixture = fixture("env_connection.json");
    // The four frames the original rejects: a length under the 9-byte header, a length over 16 MiB, a
    // JSON body that is not an object, and a JSON length past the frame.
    let cases = [
        ("corrupt_length", "00000003ff"),
        ("corrupt_oversized", "01000001ff"),
        ("corrupt_json_array", "0000000b0200000001000000025b5d"),
        ("corrupt_json_length", "0000000d02000000010000000adeadbeef"),
    ];
    for (name, hex_bytes) in cases {
        let bytes: Vec<u8> = (0..hex_bytes.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&hex_bytes[index..index + 2], 16).unwrap())
            .collect();
        let harness = scripted_daemon(Timing::default(), move |received| match received.type_ {
            REQUEST => vec![raw(bytes.clone())],
            _ => Vec::new(),
        });
        let connection = Connection::new(options(harness.command));
        let error = connection.info(None).await.expect_err(name);
        assert_error(&error, &fixture[name]);
        assert!(dpi_env::is_connection_lost(&error), "{name}");
    }
}

#[tokio::test]
async fn kill_and_abort_write_cancel_frames_for_the_request() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["kill_and_abort"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
        REQUEST => Vec::new(),
        _ => Vec::new(),
    });
    let connection = Connection::new(options(harness.command));
    connection.info(None).await.expect("hello");
    let controller = CancellationController::new();
    let started = Arc::new(Mutex::new(None));
    let record = Arc::clone(&started);
    let mut running = Box::pin(connection.request(
        "exec",
        serde_json::from_value(json!({ "command": "sleep 5", "cwd": "/work", "env": {} })).unwrap(),
        RequestOptions {
            cancellation: Some(controller.cancellation()),
            on_start: Some(Box::new(move |id, session| {
                *record.lock().unwrap() = Some((id, session));
            })),
            ..RequestOptions::default()
        },
    ));
    // Poll the request in this task until it settles, so nothing outlives the connection.
    let mut killed = false;
    let settled = loop {
        tokio::select! {
            settled = &mut running => break settled,
            _ = tokio::time::sleep(Duration::from_millis(50)), if !killed => {
                killed = true;
                let (id, session) = started.lock().unwrap().expect("onStart ran");
                // A kill for another session writes nothing.
                connection.kill(99, 999).await;
                connection.kill(id, session).await;
                controller.abort();
            }
        }
    };
    let (id, session) = started.lock().unwrap().expect("onStart ran");
    assert_eq!(
        Value::from(id),
        expected["started"]["id"],
        "the request's id"
    );
    assert_eq!(
        Value::from(session),
        expected["started"]["session"],
        "the session's id"
    );
    let error = settled.expect_err("aborted");
    assert_error(&error, &expected["settled"]);
    connection.close();

    let frames = wait_for_frames(&harness.record, 4).await;
    assert_frames(&frames, &expected["clientFrames"]);
}

#[tokio::test]
async fn an_aborted_request_the_daemon_ignores_settles_as_aborted_after_the_grace() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["abort_without_answer"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
        _ => Vec::new(),
    });
    let connection = Connection::new(options(harness.command));
    connection.info(None).await.expect("hello");
    let controller = CancellationController::new();
    let started = Instant::now();
    let mut running = Box::pin(connection.request(
        "exec",
        serde_json::from_value(json!({ "command": "sleep 5", "cwd": "/work", "env": {} })).unwrap(),
        RequestOptions {
            cancellation: Some(controller.cancellation()),
            ..RequestOptions::default()
        },
    ));
    let settled = loop {
        tokio::select! {
            settled = &mut running => break settled,
            _ = tokio::time::sleep(Duration::from_millis(50)) => controller.abort(),
        }
    };
    let error = settled.expect_err("aborted");
    assert_error(&error, &expected["settled"]);
    // The daemon never answered, so the request settles on its own after `ABORT_GRACE_MS`, not before.
    assert!(
        started.elapsed() >= Duration::from_millis(1000),
        "settled after {:?}",
        started.elapsed()
    );
    connection.close();
    let frames = wait_for_frames(&harness.record, 3).await;
    assert_frames(&frames, &expected["clientFrames"]);
}

#[tokio::test]
async fn an_abort_after_the_answer_keeps_the_result_and_writes_no_cancel() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["abort_after_answer"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
        REQUEST => vec![result(received.id, json!({ "exitCode": 0 }))],
        _ => Vec::new(),
    });
    let connection = Connection::new(options(harness.command));
    connection.info(None).await.expect("hello");
    let controller = CancellationController::new();
    let reply = connection
        .request(
            "exec",
            serde_json::from_value(json!({ "command": "true" })).unwrap(),
            RequestOptions {
                cancellation: Some(controller.cancellation()),
                ..RequestOptions::default()
            },
        )
        .await
        .expect("exec");
    controller.abort();
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(reply_value(&reply), expected["settled"]);
    connection.close();
    let frames = harness.record.lock().unwrap().clone();
    assert_frames(&frames, &expected["clientFrames"]);
}

#[tokio::test]
async fn requests_pinned_to_a_lost_session_fail_instead_of_reaching_a_new_daemon() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["pinned_session_lost"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
        REQUEST if received.id == 2 => vec![result(received.id, json!({ "exitCode": 0 }))],
        REQUEST => vec![Action::Exit(1)],
        _ => Vec::new(),
    });
    let connection = Connection::new(options(harness.command));
    let session = connection.session().await.expect("session");
    assert_eq!(Value::from(session), expected["session"]);
    let first = connection
        .request(
            "exec",
            Default::default(),
            RequestOptions {
                session: Some(session),
                ..RequestOptions::default()
            },
        )
        .await
        .expect("first exec");
    assert_eq!(reply_value(&first), expected["first"]);

    let during_loss = connection
        .request(
            "exec",
            Default::default(),
            RequestOptions {
                session: Some(session),
                ..RequestOptions::default()
            },
        )
        .await
        .expect_err("the daemon exited");
    assert_error(&during_loss, &expected["duringLoss"]);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let after_loss = connection
        .request(
            "exec",
            Default::default(),
            RequestOptions {
                session: Some(session),
                ..RequestOptions::default()
            },
        )
        .await
        .expect_err("the session is gone");
    assert_error(&after_loss, &expected["afterLoss"]);
    // No second daemon was started for the pinned request.
    let frames = harness.record.lock().unwrap().clone();
    assert_frames(&frames, &expected["clientFrames"]);
}

#[tokio::test]
async fn close_settles_pending_requests_and_refuses_new_ones() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["close_settles_pending"];
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
        _ => Vec::new(),
    });
    let connection = Arc::new(Connection::new(options(harness.command)));
    connection.info(None).await.expect("hello");
    let pending = tokio::spawn({
        let connection = Arc::clone(&connection);
        async move {
            connection
                .request(
                    "exec",
                    serde_json::from_value(json!({ "command": "sleep 5" })).unwrap(),
                    RequestOptions::default(),
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    connection.close();
    let settled = pending.await.expect("task joins").expect_err("closed");
    assert_error(&settled, &expected["settled"]);
    let after_close = connection
        .request("exec", Default::default(), RequestOptions::default())
        .await
        .expect_err("closed");
    assert_error(&after_close, &expected["afterClose"]);
    let frames = harness.record.lock().unwrap().clone();
    assert_frames(&frames, &expected["clientFrames"]);
}

#[tokio::test]
async fn keepalive_pings_only_after_a_full_interval() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["keepalive"];
    let interval = Duration::from_millis(60);
    let harness = scripted_daemon(
        Timing {
            ping_interval: Some(interval),
            ..Timing::default()
        },
        |received| match received.type_ {
            REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
            PING => vec![pong()],
            REQUEST => vec![result(received.id, json!({}))],
            _ => Vec::new(),
        },
    );
    let connection = Connection::new(options(harness.command));
    connection.info(None).await.expect("hello");

    // `setInterval` fires first after one interval: nothing is written before it.
    tokio::time::sleep(interval / 2).await;
    assert_eq!(
        harness.record.lock().unwrap().len(),
        1,
        "only the hello request so far"
    );
    tokio::time::sleep(interval + interval / 2).await;
    let frames = harness.record.lock().unwrap().clone();
    let pings: Vec<&Received> = frames.iter().filter(|frame| frame.type_ == PING).collect();
    assert!(!pings.is_empty(), "a ping after the first interval");
    // The fixture keeps the arrival time for this scenario; the wire bytes are what is compared.
    let mut expected_ping = expected["clientFrames"][1].clone();
    expected_ping.as_object_mut().unwrap().remove("t");
    assert_eq!(
        Value::Object(pings[0].wire().as_object().unwrap().clone()),
        expected_ping,
        "the ping's wire bytes"
    );
    assert_eq!(pings[0].json, json!({}));
    assert_eq!(pings[0].id, 0);
    assert!(pings[0].payload.is_empty());
    connection.close();
}

#[tokio::test]
async fn a_silent_daemon_ends_the_connection_after_the_silence_limit() {
    let fixture = fixture("env_connection.json");
    let expected = &fixture["silence_timeout"];
    let silence = Duration::from_millis(300);
    let ping = Duration::from_millis(40);
    let harness = scripted_daemon(
        Timing {
            ping_interval: Some(ping),
            silence_limit: Some(silence),
            ..Timing::default()
        },
        |received| match received.type_ {
            REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
            _ => Vec::new(),
        },
    );
    let connection = Connection::new(options(harness.command));
    connection.info(None).await.expect("hello");
    let started = Instant::now();
    let error = connection
        .request(
            "exec",
            serde_json::from_value(json!({ "command": "sleep 60" })).unwrap(),
            RequestOptions::default(),
        )
        .await
        .expect_err("the daemon is silent");
    assert_error(&error, &expected["settled"]);
    assert!(
        started.elapsed() >= silence,
        "the silence limit passed: {:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() <= silence + 3 * ping,
        "the ping that noticed it comes within an interval: {:?}",
        started.elapsed()
    );
    connection.close();

    let frames = harness.record.lock().unwrap().clone();
    let pings = frames.iter().filter(|frame| frame.type_ == PING).count();
    let expected_pings = expected["clientFrames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|frame| frame["type"] == 6)
        .count();
    assert!(pings > 0, "the original sent {expected_pings} pings");
    assert!(
        frames
            .iter()
            .filter(|frame| frame.type_ == PING)
            .all(|frame| frame.id == 0 && frame.json == json!({}) && frame.payload.is_empty())
    );
}

#[tokio::test]
async fn a_command_that_cannot_start_reports_spawn_error() {
    let fixture = fixture("env_connection.json");
    let empty = Connection::new(options(CommandSource::Command(Vec::new())));
    let error = empty.info(None).await.expect_err("no command");
    assert_error(&error, &fixture["no_daemon_command"]);

    let failing = Connection::new(options(CommandSource::Async(Arc::new(|| {
        Box::pin(async { Err("no dpi-env daemon for this host".to_string()) })
    }))));
    let error = failing.info(None).await.expect_err("command failed");
    assert_error(&error, &fixture["async_command_failure"]);

    // Node's message for a missing program is its own ("spawn ... ENOENT"); the code is the contract.
    let missing = Connection::new(options(CommandSource::Command(vec![
        "/nonexistent/dpi-env-oracle".to_string(),
    ])));
    let error = missing.info(None).await.expect_err("no such program");
    let expected = &fixture["spawn_failure"];
    assert_eq!(error.code, expected["code"].as_str().unwrap());
    assert_eq!(expected["fields"]["lost"], true);
    assert!(error.is_connection_lost());
    assert!(!error.message.is_empty());
}

#[tokio::test]
async fn frames_are_never_written_after_close() {
    // `close()` tears the session down; a later `kill` or request writes nothing to the daemon.
    let harness = scripted_daemon(Timing::default(), |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, remote_info())],
        _ => Vec::new(),
    });
    let connection = Connection::new(options(harness.command));
    connection.info(None).await.expect("hello");
    connection.close();
    tokio::time::sleep(Duration::from_millis(60)).await;
    connection.kill(1, 1).await;
    let _ = connection
        .request("noop", Default::default(), RequestOptions::default())
        .await
        .expect_err("closed");
    assert_eq!(harness.record.lock().unwrap().len(), 1);
    // The frame builder the tests rely on is the crate's own; keep its layout under test here too.
    let bytes = frame(1, 1, &json!({}), &[]);
    assert_eq!(
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        11
    );
}
