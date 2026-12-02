// `RemoteExecutionEnv` over a scripted daemon, mirroring `packages/env/src/remote-env.ts`.
//
// Every expectation comes from `tests/fixtures/env_remote_env.json`, recorded from the original:
//
//   node tools/suites/env_remote_env.mjs crates/dpi-env/tests/fixtures/env_remote_env.json
//
// Two things are compared per operation: the frames the client wrote (op, request JSON, payload
// sizes, order) and the result it returned. Where the original pipelines reads (`readTextFile` of a
// known-size file fires `READ_DEPTH` `pread`s before consuming the first), the port issues them one
// at a time - the documented "concurrency simplified to identical results" deviation - so that
// scenario compares the ops and the first request of each run instead of every frame.

mod support;

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use chord::Context;
use chord::context::background_context;
use dpi_env::connection::{Connection, ConnectionOptions};
use dpi_env::durable::error::{ExecutionError, FileError};
use dpi_env::durable::types::{
    CreateDirOptions, CreateTempFileOptions, ExecutionEnv, FileContent, FileInfo, FileListing,
    ListFilesOptions, OpenBinaryReaderOptions, RemoveOptions, ScanLinesOptions, ShellCommand,
    ShellExecOptions, ShellOutputInfo, ShellStream,
};
use dpi_env::errors::to_file_error;
use dpi_env::remote_env::{RemoteExecutionEnv, RemoteExecutionEnvOptions};
use serde_json::{Map, Value, json};
use support::*;

fn context() -> Context {
    background_context()
}

fn info() -> Value {
    remote_info()
}

/// A daemon for `RemoteExecutionEnv`: `hello` as scripted, then `respond` per request.
fn daemon<F>(hello: Value, respond: F) -> Harness
where
    F: FnMut(&Received, u64) -> Vec<Action> + Send + 'static,
{
    let mut respond = respond;
    scripted_daemon(Timing::default(), move |received| match received.type_ {
        REQUEST if received.json["op"] == "hello" => vec![result(received.id, hello.clone())],
        REQUEST => respond(received, received.id),
        _ => Vec::new(),
    })
}

fn environment(harness: &Harness, options: EnvOptions) -> RemoteExecutionEnv {
    RemoteExecutionEnv::new(RemoteExecutionEnvOptions {
        connection: Arc::new(Connection::new(ConnectionOptions {
            command: harness.command.clone(),
            on_log: None,
        })),
        id: "dpi-env:oracle".to_string(),
        cwd: "/work".to_string(),
        shell_path: options.shell_path,
        shell_env: options.shell_env,
        watch: Default::default(),
    })
}

#[derive(Default)]
struct EnvOptions {
    shell_path: Option<String>,
    shell_env: Option<std::collections::BTreeMap<String, String>>,
}

fn file_error_value(error: &FileError) -> Value {
    json!({
        "name": "FileError",
        "code": error.code.as_str(),
        "message": error.message,
        "path": error.path,
    })
}

fn execution_error_value(error: &ExecutionError) -> Value {
    let mut value = json!({
        "name": "ExecutionError",
        "code": error.code.as_str(),
        "message": error.message,
    });
    if let Some(spill) = &error.spill_path {
        value["spillPath"] = json!(spill);
    }
    value
}

fn file_ok(value: Value) -> Value {
    json!({ "ok": true, "value": value })
}

fn file_err(error: &FileError) -> Value {
    json!({ "ok": false, "error": file_error_value(error) })
}

fn exec_ok(result: dpi_env::durable::types::ShellExecResult) -> Value {
    let mut value = Map::new();
    value.insert("exitCode".to_string(), json!(result.exit_code));
    if let Some(spill) = result.spill_path {
        value.insert("spillPath".to_string(), json!(spill));
    }
    json!({ "ok": true, "value": Value::Object(value) })
}

fn exec_err(error: &ExecutionError) -> Value {
    json!({ "ok": false, "error": execution_error_value(error) })
}

/// `mtimeMs` is a JS number: an integral value is written without a fraction.
fn number(value: f64) -> Value {
    if value.fract() == 0.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn file_info_value(info: &FileInfo) -> Value {
    let mtime = number(info.mtime_ms);
    json!({
        "name": info.name,
        "path": info.path,
        "kind": match info.kind {
            dpi_env::durable::types::FileKind::File => "file",
            dpi_env::durable::types::FileKind::Directory => "directory",
            dpi_env::durable::types::FileKind::Symlink => "symlink",
        },
        "size": info.size,
        "mtimeMs": mtime,
    })
}

fn listing_value(listing: &FileListing) -> Value {
    json!({
        "entries": listing
            .entries
            .iter()
            .map(|entry| json!({
                "path": entry.path,
                "kind": match entry.kind {
                    dpi_env::durable::types::FileKind::File => "file",
                    dpi_env::durable::types::FileKind::Directory => "directory",
                    dpi_env::durable::types::FileKind::Symlink => "symlink",
                },
            }))
            .collect::<Vec<Value>>(),
        "truncated": listing.truncated,
    })
}

/// The ops of a run of frames, in order, each run once.
fn op_runs(frames: &[Value]) -> Vec<String> {
    let mut ops: Vec<String> = Vec::new();
    for frame in frames {
        let op = frame["json"]["op"].as_str().unwrap_or_default().to_string();
        if ops.last() != Some(&op) {
            ops.push(op);
        }
    }
    ops
}

/// Wait until the daemon recorded every op run the fixture names.
///
/// Two things make the record lag the call: the port issues pipelined reads one at a time (so a run
/// is shorter, never longer) and closes read handles from a drop guard.
async fn settled(harness: &Harness, expected: &Value) -> Vec<Received> {
    let expected_runs = op_runs(expected.as_array().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let frames = harness.record.lock().unwrap().clone();
        if op_runs(&wire_lengths(&frames)) == expected_runs {
            return frames;
        }
        if std::time::Instant::now() > deadline {
            panic!(
                "recorded ops {:?}, expected {expected_runs:?}",
                op_runs(&wire_lengths(&frames))
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
}

/// Compare the client's frames with the fixture's, ids included.
async fn assert_frames(harness: &Harness, expected: &Value) {
    let actual = settled(harness, expected).await;
    assert_eq!(Value::Array(wire_lengths(&actual)), *expected);
}

/// Compare the ops in order, and the first frame of each run - the port reads sequentially where the
/// original pipelines, so later frames of a run differ in ids and offsets.
async fn assert_frame_runs(harness: &Harness, expected: &Value) {
    fn runs(frames: &[Value]) -> Vec<Value> {
        let mut out: Vec<Value> = Vec::new();
        let mut last: Option<String> = None;
        for frame in frames {
            let op = frame["json"]["op"].as_str().unwrap_or_default().to_string();
            if last.as_deref() == Some(op.as_str()) {
                continue;
            }
            last = Some(op);
            out.push(frame.clone());
        }
        out
    }
    // The ids of later runs differ when the original pipelined more requests than the port sends;
    // `env_connection` pins the id allocation itself.
    fn without_ids(frames: &[Value]) -> Vec<Value> {
        frames
            .iter()
            .map(|frame| {
                let mut frame = frame.clone();
                frame.as_object_mut().unwrap().remove("id");
                frame
            })
            .collect()
    }
    let actual = settled(harness, expected).await;
    let actual: Vec<Value> = without_ids(&wire_lengths(&actual));
    let expected: Vec<Value> = without_ids(expected.as_array().unwrap());
    assert_eq!(Value::Array(runs(&actual)), Value::Array(runs(&expected)));
}

fn expected_result(fixture: &Value, name: &str) -> Value {
    fixture[name]["result"].clone()
}

#[tokio::test]
async fn read_text_file_reads_the_known_size_in_one_opened_handle() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| match received.json["op"].as_str() {
        Some("open") => vec![result(
            id,
            json!({ "handle": 1, "stat": { "name": "file.txt", "kind": "file", "size": 11, "mtimeSec": 1700000000, "mtimeNsec": 500000000 } }),
        )],
        Some("pread") => vec![result_with(id, json!({}), b"hello world")],
        Some("close") => vec![result(id, json!({}))],
        _ => Vec::new(),
    });
    let env = environment(&harness, EnvOptions::default());
    let text = env
        .read_text_file("file.txt", &context())
        .await
        .expect("read");
    assert_eq!(
        file_ok(json!(text)),
        expected_result(&fixture, "read_text_file")
    );
    let frames = settled(&harness, &fixture["read_text_file"]["clientFrames"]).await;
    assert_frame_runs(&harness, &fixture["read_text_file"]["clientFrames"]).await;
    // The port reads sequentially: one `pread` of the whole size, then the close.
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame.json["op"] == "pread")
            .count(),
        1
    );
}

#[tokio::test]
async fn read_text_file_of_unknown_size_reads_until_an_empty_chunk() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| match received.json["op"].as_str() {
        Some("open") => vec![result(
            id,
            json!({ "handle": 1, "stat": { "name": "fifo", "kind": "file", "size": 0, "mtimeSec": 0, "mtimeNsec": 0 } }),
        )],
        Some("pread") if received.json.get("offset").is_none() => {
            // The first read returns data, the second the end of the stream.
            let first = received.id == 3;
            vec![result_with(
                id,
                json!({}),
                if first { b"streamed" } else { b"" },
            )]
        }
        Some("close") => vec![result(id, json!({}))],
        _ => Vec::new(),
    });
    let env = environment(&harness, EnvOptions::default());
    let text = env.read_text_file("fifo", &context()).await.expect("read");
    assert_eq!(
        file_ok(json!(text)),
        expected_result(&fixture, "read_text_file_unknown_size")
    );
    assert_frames(
        &harness,
        &fixture["read_text_file_unknown_size"]["clientFrames"],
    )
    .await;
}

#[tokio::test]
async fn read_binary_file_returns_the_bytes() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| match received.json["op"].as_str() {
        Some("open") => vec![result(
            id,
            json!({ "handle": 1, "stat": { "name": "blob", "kind": "file", "size": 4, "mtimeSec": 0, "mtimeNsec": 0 } }),
        )],
        Some("pread") => vec![result_with(id, json!({}), &[0, 1, 254, 255])],
        Some("close") => vec![result(id, json!({}))],
        _ => Vec::new(),
    });
    let env = environment(&harness, EnvOptions::default());
    let bytes = env
        .read_binary_file("blob", &context())
        .await
        .expect("read");
    assert_eq!(
        file_ok(json!({
            "bytesBase64": base64::engine::general_purpose::STANDARD.encode(&bytes),
        })),
        expected_result(&fixture, "read_binary_file")
    );
    assert_frames(&harness, &fixture["read_binary_file"]["clientFrames"]).await;
}

#[tokio::test]
async fn binary_reader_fstats_reads_in_chunks_and_scans_on_the_daemon() {
    let fixture = fixture("env_remote_env.json");
    let pread_index = Arc::new(Mutex::new(0usize));
    let harness = daemon(info(), move |received, id| {
        match received.json["op"].as_str() {
            Some("open") => vec![result(
                id,
                json!({ "handle": 7, "stat": { "name": "data", "kind": "file", "size": 700000, "mtimeSec": 1700000000, "mtimeNsec": 500000000 } }),
            )],
            Some("fstat") => vec![result(
                id,
                json!({ "name": "data", "kind": "file", "size": 700000, "mtimeSec": 1700000000, "mtimeNsec": 500000000 }),
            )],
            Some("pread") => {
                let mut index = pread_index.lock().unwrap();
                *index += 1;
                let length = received.json["length"].as_u64().unwrap() as usize;
                let fill = [0x61u8, 0x62, 0x63][(*index - 1).min(2)];
                vec![result_with(id, json!({}), &vec![fill; length])]
            }
            Some("scanLines") => vec![result(
                id,
                json!({
                    "newlines": 9,
                    "start": 0,
                    "end": 11,
                    "firstLineEnd": 5,
                    "lastLineStart": 6,
                    "selectedBytes": 11,
                    "firstLineBytes": 5,
                }),
            )],
            Some("close") => vec![result(id, json!({}))],
            _ => Vec::new(),
        }
    });
    let env = environment(&harness, EnvOptions::default());
    let reader = env
        .open_binary_reader("data", OpenBinaryReaderOptions::default(), &context())
        .await
        .expect("open");
    let info = reader.info(&context()).await.expect("info");
    let bytes = reader.read(0, 600_000, &context()).await.expect("read");
    let scan = reader
        .scan_lines(
            ScanLinesOptions {
                start_line: 1,
                end_line: Some(2),
            },
            &context(),
        )
        .await
        .expect("scan");
    reader.close(&context()).await;

    let expected = expected_result(&fixture, "open_binary_reader");
    assert_eq!(file_ok(file_info_value(&info)), expected["info"]);
    assert_eq!(json!(bytes.len()), expected["read"]);
    assert_eq!(
        file_ok(json!({
            "newlines": scan.newlines,
            "start": scan.start,
            "end": scan.end,
            "firstLineEnd": scan.first_line_end,
            "lastLineStart": scan.last_line_start,
            "selectedBytes": scan.selected_bytes,
            "firstLineBytes": scan.first_line_bytes,
        })),
        expected["scan"]
    );
    assert_frames(&harness, &fixture["open_binary_reader"]["clientFrames"]).await;
}

#[tokio::test]
async fn read_text_lines_reads_lines_over_positional_reads() {
    let fixture = fixture("env_remote_env.json");
    let preads = Arc::new(Mutex::new(0usize));
    let harness = daemon(info(), move |received, id| {
        match received.json["op"].as_str() {
            Some("open") => vec![result(
                id,
                json!({ "handle": 1, "stat": { "name": "lines", "kind": "file", "size": 12, "mtimeSec": 0, "mtimeNsec": 0 } }),
            )],
            Some("pread") => {
                let mut count = preads.lock().unwrap();
                *count += 1;
                let bytes: &[u8] = match *count {
                    1 => b"one\ntwo\n",
                    2 => b"three",
                    _ => b"",
                };
                vec![result_with(id, json!({}), bytes)]
            }
            Some("close") => vec![result(id, json!({}))],
            _ => Vec::new(),
        }
    });
    let env = environment(&harness, EnvOptions::default());
    let lines = env
        .read_text_lines("lines", Default::default(), &context())
        .await
        .expect("lines");
    assert_eq!(
        file_ok(json!(lines)),
        expected_result(&fixture, "read_text_lines")
    );
    assert_frames(&harness, &fixture["read_text_lines"]["clientFrames"]).await;
}

#[tokio::test]
async fn write_file_sends_the_bytes_in_the_write_request() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| match received.json["op"].as_str() {
        Some("write") if received.json["keep"] == false => vec![result(id, json!({}))],
        _ => Vec::new(),
    });
    let env = environment(&harness, EnvOptions::default());
    env.write_file("out.txt", FileContent::Text("hello\n".into()), &context())
        .await
        .expect("write");
    // A unit result: `undefined` is dropped by `JSON.stringify`, so the fixture holds only `ok`.
    assert_eq!(
        json!({ "ok": true }),
        expected_result(&fixture, "write_file_small")
    );
    assert_frames(&harness, &fixture["write_file_small"]["clientFrames"]).await;
}

#[tokio::test]
async fn write_file_of_several_chunks_opens_a_handle_and_appends() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| match received.json["op"].as_str() {
        Some("write") => vec![result(id, json!({ "handle": 3 }))],
        Some("writeChunk") => vec![result(id, json!({}))],
        Some("close") => vec![result(id, json!({}))],
        _ => Vec::new(),
    });
    let env = environment(&harness, EnvOptions::default());
    env.write_file(
        "big.bin",
        FileContent::Bytes(vec![7u8; 2 * 512 * 1024 + 10]),
        &context(),
    )
    .await
    .expect("write");
    assert_frames(&harness, &fixture["write_file_chunked"]["clientFrames"]).await;
}

#[tokio::test]
async fn append_file_sends_append_and_no_handle() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| match received.json["op"].as_str() {
        Some("write") if received.json["append"] == true => vec![result(id, json!({}))],
        _ => Vec::new(),
    });
    let env = environment(&harness, EnvOptions::default());
    env.append_file("log.txt", FileContent::Text("more\n".into()), &context())
        .await
        .expect("append");
    assert_frames(&harness, &fixture["append_file"]["clientFrames"]).await;
}

#[tokio::test]
async fn truncate_flush_rename_and_remove_use_their_ops() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |_received, id| vec![result(id, json!({}))]);
    let env = environment(&harness, EnvOptions::default());
    env.truncate_file("out.txt", 4, &context())
        .await
        .expect("truncate");
    env.flush_file("out.txt", &context()).await.expect("flush");

    let expected = expected_result(&fixture, "truncate_and_flush");
    assert_eq!(
        json!({ "truncated": { "ok": true }, "flushed": { "ok": true } }),
        expected
    );
    assert_frames(&harness, &fixture["truncate_and_flush"]["clientFrames"]).await;

    let harness = daemon(info(), |_received, id| vec![result(id, json!({}))]);
    let env = environment(&harness, EnvOptions::default());
    env.rename_file("a.txt", "b.txt", &context())
        .await
        .expect("rename");
    assert_frames(&harness, &fixture["rename_file"]["clientFrames"]).await;

    let harness = daemon(info(), |_received, id| vec![result(id, json!({}))]);
    let env = environment(&harness, EnvOptions::default());
    env.create_dir("new", CreateDirOptions { recursive: true }, &context())
        .await
        .expect("mkdir");
    env.remove(
        "new",
        RemoveOptions {
            recursive: true,
            force: true,
        },
        &context(),
    )
    .await
    .expect("rm");
    let expected = expected_result(&fixture, "create_and_remove");
    assert_eq!(
        json!({ "created": { "ok": true }, "removed": { "ok": true } }),
        expected
    );
    assert_frames(&harness, &fixture["create_and_remove"]["clientFrames"]).await;
}

#[tokio::test]
async fn file_info_reports_kind_size_and_mtime_and_rejects_other_kinds() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| {
        let name = received.json["path"].as_str().unwrap_or_default();
        if name.ends_with("socket") {
            vec![result(
                id,
                json!({ "name": "socket", "kind": "other", "size": 0, "mtimeSec": 0, "mtimeNsec": 0 }),
            )]
        } else {
            vec![result(
                id,
                json!({ "name": "link", "kind": "symlink", "size": 3, "mtimeSec": 1600000000, "mtimeNsec": 250000000 }),
            )]
        }
    });
    let env = environment(&harness, EnvOptions::default());
    let link = env.file_info("link", &context()).await.expect("symlink");
    let other = env
        .file_info("socket", &context())
        .await
        .expect_err("other");
    let expected = expected_result(&fixture, "file_info");
    assert_eq!(file_ok(file_info_value(&link)), expected["symlink"]);
    assert_eq!(file_err(&other), expected["other"]);
    assert_frames(&harness, &fixture["file_info"]["clientFrames"]).await;
}

#[tokio::test]
async fn list_dir_sorts_by_raw_bytes_and_drops_vanished_entries() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| match received.json["op"].as_str() {
        Some("opendir") => vec![result(id, json!({ "handle": 2 }))],
        Some("readdir") => vec![result(
            id,
            json!({
                "done": true,
                "entries": [
                    { "name": "b.txt", "raw": [98, 46, 116, 120, 116], "info": { "name": "b.txt", "kind": "file", "size": 1, "mtimeSec": 1700000000, "mtimeNsec": 500000000 } },
                    { "name": "a.txt", "raw": [97, 46, 116, 120, 116], "info": { "name": "a.txt", "kind": "file", "size": 2, "mtimeSec": 1700000000, "mtimeNsec": 500000000 } },
                    { "name": "gone", "info": { "name": "gone", "kind": "file", "size": 0, "mtimeSec": 0, "mtimeNsec": 0 }, "error": { "code": "ENOENT", "message": "gone" } },
                    { "name": "dir", "raw": [100, 105, 114], "info": { "name": "dir", "kind": "directory", "size": 4096, "mtimeSec": 1700000000, "mtimeNsec": 500000000 } }
                ]
            }),
        )],
        Some("close") => vec![result(id, json!({}))],
        _ => Vec::new(),
    });
    let env = environment(&harness, EnvOptions::default());
    let entries = env.list_dir("sub", &context()).await.expect("list_dir");
    assert_eq!(
        file_ok(json!(
            entries.iter().map(file_info_value).collect::<Vec<Value>>()
        )),
        expected_result(&fixture, "list_dir")
    );
    assert_frames(&harness, &fixture["list_dir"]["clientFrames"]).await;
}

#[tokio::test]
async fn dir_reader_pages_stop_at_max_entries() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| match received.json["op"].as_str() {
        Some("opendir") => vec![result(id, json!({ "handle": 4 }))],
        Some("readdir") => vec![result(
            id,
            json!({
                "done": false,
                "entries": [
                    { "name": "a", "info": { "name": "a", "kind": "file", "size": 1, "mtimeSec": 1700000000, "mtimeNsec": 500000000 } },
                    { "name": "b", "info": { "name": "b", "kind": "file", "size": 2, "mtimeSec": 1700000000, "mtimeNsec": 500000000 } },
                    { "name": "c", "info": { "name": "c", "kind": "file", "size": 3, "mtimeSec": 1700000000, "mtimeNsec": 500000000 } }
                ]
            }),
        )],
        Some("close") => vec![result(id, json!({}))],
        _ => Vec::new(),
    });
    let env = environment(&harness, EnvOptions::default());
    let reader = env.open_dir_reader("sub", &context()).await.expect("open");
    let page = reader.next(2, &context()).await.expect("page");
    reader.close(&context()).await;
    assert_eq!(
        file_ok(json!({
            "entries": page.entries.iter().map(file_info_value).collect::<Vec<Value>>(),
            "done": page.done,
        })),
        expected_result(&fixture, "open_dir_reader")
    );
    assert_frames(&harness, &fixture["open_dir_reader"]["clientFrames"]).await;
}

#[tokio::test]
async fn canonical_path_comes_from_the_daemon() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |_received, id| {
        vec![result(id, json!({ "path": "/work/real" }))]
    });
    let env = environment(&harness, EnvOptions::default());
    let real = env
        .canonical_path("link", &context())
        .await
        .expect("realpath");
    assert_eq!(
        file_ok(json!(real)),
        expected_result(&fixture, "canonical_path")
    );
    assert_frames(&harness, &fixture["canonical_path"]["clientFrames"]).await;
}

#[tokio::test]
async fn exists_maps_not_found_to_false_and_keeps_other_errors() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| {
        let name = received.json["path"].as_str().unwrap_or_default();
        if name.ends_with("missing") {
            vec![error(
                id,
                json!({ "code": "ENOENT", "message": "no such file" }),
            )]
        } else if name.ends_with("denied") {
            vec![error(id, json!({ "code": "EACCES", "message": "denied" }))]
        } else {
            vec![result(
                id,
                json!({ "name": "there", "kind": "file", "size": 1, "mtimeSec": 0, "mtimeNsec": 0 }),
            )]
        }
    });
    let env = environment(&harness, EnvOptions::default());
    let present = env.exists("there", &context()).await.expect("present");
    let missing = env.exists("missing", &context()).await.expect("missing");
    let denied = env.exists("denied", &context()).await.expect_err("denied");
    let expected = expected_result(&fixture, "exists");
    assert_eq!(file_ok(json!(present)), expected["present"]);
    assert_eq!(file_ok(json!(missing)), expected["missing"]);
    assert_eq!(file_err(&denied), expected["denied"]);
    assert_frames(&harness, &fixture["exists"]["clientFrames"]).await;
}

#[tokio::test]
async fn temp_directories_and_files_are_named_by_the_daemon() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| match received.json["op"].as_str() {
        Some("mkdtemp") => vec![result(id, json!({ "path": "/tmp/tmp-x1y2" }))],
        Some("write") => vec![result(id, json!({}))],
        _ => Vec::new(),
    });
    let env = environment(&harness, EnvOptions::default());
    let dir = env
        .create_temp_dir(Some("oracle-"), &context())
        .await
        .expect("temp dir");
    assert_eq!(file_ok(json!(dir)), expected_result(&fixture, "temp_dir"));
    assert_frame_runs(&harness, &fixture["temp_dir"]["clientFrames"]).await;

    let harness = daemon(info(), |received, id| match received.json["op"].as_str() {
        Some("mkdtemp") => vec![result(id, json!({ "path": "/tmp/tmp-x1y2" }))],
        Some("write") => vec![result(id, json!({}))],
        _ => Vec::new(),
    });
    let env = environment(&harness, EnvOptions::default());
    let file = env
        .create_temp_file(CreateTempFileOptions::default(), &context())
        .await
        .expect("temp file");
    let expected = expected_result(&fixture, "temp_file");
    assert_eq!(
        json!({
            "succeeded": true,
            "dir": file[..file.rfind('/').unwrap_or_default()],
            "nameLength": file.len() - file.rfind('/').unwrap_or_default() - 1,
        }),
        expected
    );
    // The UUID is random; the request's shape is what the fixture can constrain.
    let frames = harness.record.lock().unwrap().clone();
    let names: Vec<&str> = frames
        .iter()
        .map(|frame| frame.json["op"].as_str().unwrap_or_default())
        .collect();
    let expected_names: Vec<&str> = fixture["temp_file"]["clientFrames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|frame| frame["json"]["op"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(names, expected_names);
    let write = frames
        .iter()
        .find(|frame| frame.json["op"] == "write")
        .expect("a write request");
    assert_eq!(write.json["append"], false);
    assert_eq!(write.json["parents"], false);
    assert_eq!(
        write.json["path"].as_str().unwrap().len() - "/tmp/tmp-x1y2/".len(),
        fixture["temp_file"]["result"]["nameLength"]
            .as_u64()
            .unwrap() as usize
    );
}

#[tokio::test]
async fn exec_sends_the_merged_environment_and_reports_output_events() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |_received, id| {
        vec![
            event(
                id,
                json!({ "kind": "output", "stream": "stdout" }),
                b"out\n",
            ),
            event(
                id,
                json!({
                    "kind": "output",
                    "stream": "stderr",
                    "skipped": { "bytes": 5, "newlines": 1, "endsWithNewline": true },
                }),
                b"err\n",
            ),
            result(id, json!({ "exitCode": 0, "spillPath": "/tmp/spill.txt" })),
        ]
    });
    let env = environment(
        &harness,
        EnvOptions {
            shell_path: None,
            shell_env: None,
        },
    );
    let output: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&output);
    let record = Arc::new(Mutex::new(None));
    let settled = Arc::clone(&record);
    let result = env
        .exec(
            ShellCommand::Shell("echo out".to_string()),
            Some(ShellExecOptions {
                cwd: Some("sub".to_string()),
                env: Some([("B".to_string(), "two".to_string())].into_iter().collect()),
                timeout: Some(5.0),
                // The fixture's `onOutput` doubles for both callbacks; the context is not passed.
                on_output: Some(Arc::new(move |text: &str, info: ShellOutputInfo| {
                    *settled.lock().unwrap() = Some(info.stream);
                    sink.lock().unwrap().push(exec_output_value(text, info));
                })),
                ..ShellExecOptions::default()
            }),
            &context(),
        )
        .await
        .expect("exec");
    let expected = expected_result(&fixture, "exec_shell");
    assert_eq!(exec_ok(result), expected["result"]);
    assert_eq!(
        Value::Array(output.lock().unwrap().clone()),
        expected["output"]
    );
    assert_frames(&harness, &fixture["exec_shell"]["clientFrames"]).await;
}

/// One `onOutput` call as the suite records it.
fn exec_output_value(text: &str, info: ShellOutputInfo) -> Value {
    let stream = match info.stream {
        ShellStream::Stdout => "stdout",
        ShellStream::Stderr => "stderr",
    };
    match info.skipped {
        None => json!({ "text": text, "info": { "stream": stream } }),
        Some(skipped) => json!({
            "text": text,
            "info": {
                "stream": stream,
                "skipped": {
                    "bytes": skipped.bytes,
                    "newlines": skipped.newlines,
                    "endsWithNewline": skipped.ends_with_newline,
                },
            },
        }),
    }
}

#[tokio::test]
async fn exec_carries_the_shell_path_spill_and_window_options() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |_received, id| {
        vec![result(
            id,
            json!({ "exitCode": 2, "spillPath": "/tmp/s.1" }),
        )]
    });
    let env = environment(
        &harness,
        EnvOptions {
            shell_path: Some("/bin/bash".to_string()),
            shell_env: Some([("P".to_string(), "q".to_string())].into_iter().collect()),
        },
    );
    let result = env
        .exec(
            ShellCommand::Shell("big".to_string()),
            Some(ShellExecOptions {
                env: Some([("D".to_string(), "4".to_string())].into_iter().collect()),
                spill: Some(dpi_env::durable::types::ShellSpillOptions {
                    after_bytes: 10,
                    after_lines: 2,
                }),
                window: Some(dpi_env::durable::types::ShellOutputWindow {
                    max_bytes: 100,
                    max_lines: 20,
                    min_interval_ms: 10,
                    bytes_per_second: 1000,
                }),
                ..ShellExecOptions::default()
            }),
            &context(),
        )
        .await
        .expect("exec");
    assert_eq!(
        exec_ok(result),
        expected_result(&fixture, "exec_shell_path_spill_window")
    );
    assert_frames(
        &harness,
        &fixture["exec_shell_path_spill_window"]["clientFrames"],
    )
    .await;
}

#[tokio::test]
async fn exec_with_an_argv_command_sends_the_argv() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |_received, id| {
        vec![result(id, json!({ "exitCode": 1 }))]
    });
    let env = environment(&harness, EnvOptions::default());
    let result = env
        .exec(
            ShellCommand::Argv(vec![
                "sh".to_string(),
                "-c".to_string(),
                "exit 1".to_string(),
            ]),
            Some(ShellExecOptions {
                inherit_env: Some(false),
                env: Some([("C".to_string(), "3".to_string())].into_iter().collect()),
                cwd: Some("/work".to_string()),
                ..ShellExecOptions::default()
            }),
            &context(),
        )
        .await
        .expect("exec");
    assert_eq!(exec_ok(result), expected_result(&fixture, "exec_argv"));
    assert_frames(&harness, &fixture["exec_argv"]["clientFrames"]).await;
}

#[tokio::test]
async fn exec_error_codes_map_onto_execution_errors() {
    let fixture = fixture("env_remote_env.json");
    let bodies = Arc::new(Mutex::new(vec![
        json!({ "code": "timeout", "message": "timeout", "spillPath": "/tmp/s" }),
        json!({ "code": "aborted", "message": "aborted" }),
        json!({ "code": "shell_unavailable", "message": "no shell" }),
        json!({ "code": "spawn_error", "message": "cannot spawn" }),
        json!({ "code": "ENOENT", "message": "no such file" }),
    ]));
    let queue = Arc::clone(&bodies);
    let harness = daemon(info(), move |_received, id| {
        let mut queue = queue.lock().unwrap();
        let body = if queue.is_empty() {
            json!({ "code": "unknown", "message": "unexpected" })
        } else {
            queue.remove(0)
        };
        vec![error(id, body)]
    });
    let env = environment(&harness, EnvOptions::default());
    let mut observed = Vec::new();
    for command in ["a", "b", "c", "d", "e"] {
        let error = env
            .exec(
                ShellCommand::Shell(command.to_string()),
                Some(ShellExecOptions {
                    timeout: Some(5.0),
                    ..ShellExecOptions::default()
                }),
                &context(),
            )
            .await
            .expect_err(command);
        observed.push(exec_err(&error));
    }
    assert_eq!(
        Value::Array(observed),
        expected_result(&fixture, "exec_errors")
    );
    assert_frame_runs(&harness, &fixture["exec_errors"]["clientFrames"]).await;
}

#[tokio::test]
async fn exec_rejects_invalid_timeouts_without_a_request() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |_received, id| vec![result(id, json!({}))]);
    let env = environment(&harness, EnvOptions::default());
    let mut observed = Vec::new();
    for timeout in [0.0, -1.0, 3_000_000.0] {
        let error = env
            .exec(
                ShellCommand::Shell("a".to_string()),
                Some(ShellExecOptions {
                    timeout: Some(timeout),
                    ..ShellExecOptions::default()
                }),
                &context(),
            )
            .await
            .expect_err("invalid timeout");
        observed.push(exec_err(&error));
    }
    assert_eq!(
        Value::Array(observed),
        expected_result(&fixture, "exec_invalid_timeout")
    );
    assert_eq!(
        harness.record.lock().unwrap().len(),
        0,
        "nothing is sent for an invalid timeout"
    );
}

#[tokio::test]
async fn list_files_checks_features_and_parses_the_kind_records() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |received, id| {
        if received.json["op"] == "listFiles" {
            let payload = [
                b"fsrc/a.ts\0".as_slice(),
                b"dsrc/lib\0".as_slice(),
                b"llink\0".as_slice(),
                b"xignored\0".as_slice(),
                b"funterminated".as_slice(),
            ]
            .concat();
            vec![result_with(id, json!({ "truncated": true }), &payload)]
        } else {
            Vec::new()
        }
    });
    let env = environment(&harness, EnvOptions::default());
    let listing = env
        .list_files(
            "src",
            Some(ListFilesOptions {
                hidden: Some(true),
                max_entries: Some(5),
                exclude: Some(vec!["x".to_string()]),
                ..ListFilesOptions::default()
            }),
            &context(),
        )
        .await
        .expect("list_files");
    assert_eq!(
        file_ok(listing_value(&listing)),
        expected_result(&fixture, "list_files")
    );
    assert_frames(&harness, &fixture["list_files"]["clientFrames"]).await;
}

#[tokio::test]
async fn list_files_reports_a_daemon_that_cannot_list() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(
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
            "features": ["process", "pty"],
        }),
        |_received, id| vec![result(id, json!({}))],
    );
    let env = environment(&harness, EnvOptions::default());
    let error = env
        .list_files("src", None, &context())
        .await
        .expect_err("not supported");
    assert_eq!(
        file_err(&error),
        expected_result(&fixture, "list_files_unsupported")
    );
    assert_frames(&harness, &fixture["list_files_unsupported"]["clientFrames"]).await;
}

#[tokio::test]
async fn list_files_validates_its_numeric_options() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |_received, id| vec![result(id, json!({}))]);
    let env = environment(&harness, EnvOptions::default());
    let error = env
        .list_files(
            "src",
            Some(ListFilesOptions {
                max_bytes: Some(u64::MAX),
                ..ListFilesOptions::default()
            }),
            &context(),
        )
        .await
        .expect_err("invalid option");
    assert_eq!(
        file_err(&error),
        expected_result(&fixture, "list_files_invalid_options")
    );
    // The remote path is resolved first, so the daemon only sees `hello`.
    assert_frames(
        &harness,
        &fixture["list_files_invalid_options"]["clientFrames"],
    )
    .await;
}

#[tokio::test]
async fn paths_resolve_tilde_file_urls_and_relative_segments() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |_received, id| vec![result(id, json!({}))]);
    let env = environment(&harness, EnvOptions::default());
    let context = context();
    let observed = json!({
        "tilde": file_ok(json!(env.absolute_path("~", &context).await.expect("tilde"))),
        "homeFile": file_ok(json!(env.absolute_path("~/notes.txt", &context).await.expect("home"))),
        "fileUrl": file_ok(json!(env.absolute_path("file:///work/a%20b.txt", &context).await.expect("url"))),
        "relative": file_ok(json!(env.absolute_path("sub/./x/../y", &context).await.expect("relative"))),
        "joined": file_ok(json!(
            env.join_path(
                &["a".to_string(), "b".to_string(), "..".to_string(), "c".to_string()],
                &context,
            )
            .await
            .expect("join")
        )),
    });
    assert_eq!(observed, expected_result(&fixture, "paths"));
    assert_frames(&harness, &fixture["paths"]["clientFrames"]).await;
}

#[tokio::test]
async fn an_aborted_context_sends_no_request() {
    let fixture = fixture("env_remote_env.json");
    let harness = daemon(info(), |_received, id| vec![result(id, json!({}))]);
    let env = environment(&harness, EnvOptions::default());
    // A context whose abort signal has fired: `abortResult` short-circuits before the daemon.
    let controller = chord::context::AbortController::new();
    controller.abort(chord::context::AbortReason::default());
    let aborted_context = chord::context::with_abort_signal(controller.signal(), &context());
    let error = env
        .read_text_file("file.txt", &aborted_context)
        .await
        .expect_err("aborted");
    assert_eq!(
        file_err(&error),
        expected_result(&fixture, "abort_before_request")
    );
    assert_eq!(harness.record.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn node_error_codes_map_onto_file_error_codes() {
    let fixture = fixture("env_remote_env.json");
    let expected = fixture["to_file_error"].as_array().unwrap().clone();
    for case in expected {
        let input = case["input"].as_str().unwrap();
        let expected = &case["output"];
        let error = match input {
            "no-path" => to_file_error(
                &dpi_env::connection::RemoteError::from_fields(
                    json!({ "code": "ENOENT", "message": "gone" }),
                ),
                Some("/fallback"),
            ),
            "plain-error" => dpi_env::errors::to_file_error_unknown("boom", None),
            code => to_file_error(
                &dpi_env::connection::RemoteError::from_fields(
                    json!({ "code": code, "message": format!("{code} failed"), "path": "/x" }),
                ),
                None,
            ),
        };
        assert_eq!(
            error.code.as_str(),
            expected["code"].as_str().unwrap(),
            "{input}"
        );
        assert_eq!(
            error.message,
            expected["message"].as_str().unwrap(),
            "{input}"
        );
        assert_eq!(
            error.path.as_deref(),
            expected.get("path").and_then(Value::as_str),
            "{input}"
        );
    }
}
