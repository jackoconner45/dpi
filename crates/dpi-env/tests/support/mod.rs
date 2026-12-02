// Test support: a scripted dpi-env daemon attached in-process, for the `env_*` oracle tests.
//
// The original `packages/env` starts its daemon as a child process and speaks the framed protocol
// over its pipes. `dpi_env::connection::CommandSource::Duplex` is the crate's test-only seam for
// exactly that: the connection attaches in-process pipe pairs instead of spawning a child. This
// module provides the daemon on the other ends - it records every frame the client writes and
// answers from the handler the test gives it - so a test can compare the client's wire output with
// a fixture recorded from the original.
//
// Each `env_*` test binary uses a different subset of these helpers, so unused ones are expected.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dpi_env::connection::{CommandSource, DuplexDaemon, DuplexLaunch, frame};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

/// Frame types of `packages/env/docs/protocol.md`.
pub const REQUEST: u8 = 1;
/// A successful reply.
pub const RESULT: u8 = 2;
/// A failure reply.
pub const ERROR: u8 = 3;
/// A progress event of a pending request.
pub const EVENT: u8 = 4;
/// A cancel or kill of a request.
pub const CANCEL: u8 = 5;
/// Keepalive.
pub const PING: u8 = 6;

/// One frame the client wrote, as the daemon saw it.
#[derive(Clone, Debug, PartialEq)]
pub struct Received {
    pub type_: u8,
    pub id: u64,
    pub json: Value,
    pub payload: Vec<u8>,
    pub length: usize,
}

/// Every frame the scripted daemon received, in arrival order.
pub type Record = Arc<Mutex<Vec<Received>>>;

/// One thing the scripted daemon does in reply to an inbound frame.
pub enum Action {
    /// Write these frame bytes.
    Frame(Vec<u8>),
    /// Write this text to stderr, as the daemon's diagnostics.
    Stderr(String),
    /// Stop: report this exit code, then close every pipe.
    Exit(i32),
}

/// A RESULT frame.
pub fn result(id: u64, json: Value) -> Action {
    Action::Frame(frame(RESULT, id, &json, &[]))
}

/// A RESULT frame carrying payload bytes.
pub fn result_with(id: u64, json: Value, payload: &[u8]) -> Action {
    Action::Frame(frame(RESULT, id, &json, payload))
}

/// An ERROR frame.
pub fn error(id: u64, json: Value) -> Action {
    Action::Frame(frame(ERROR, id, &json, &[]))
}

/// An EVENT frame of a pending request.
pub fn event(id: u64, json: Value, payload: &[u8]) -> Action {
    Action::Frame(frame(EVENT, id, &json, payload))
}

/// The keepalive answer the real daemon sends.
pub fn pong() -> Action {
    Action::Frame(frame(PING, 0, &json!({}), &[]))
}

/// Exactly these bytes, for a frame the client must reject.
pub fn raw(bytes: Vec<u8>) -> Action {
    Action::Frame(bytes)
}

/// A scripted daemon and the connection command that starts it.
pub struct Harness {
    pub record: Record,
    pub command: CommandSource,
}

/// How the scripted daemon behaves on the wire, and the connection's timing overrides.
#[derive(Clone, Default)]
pub struct Timing {
    /// Output the daemon writes before its `PI-ENV <token>` sync line, like a login banner.
    pub sync_noise: Option<&'static str>,
    /// Write every outbound byte range in pieces of this many bytes; `0` writes each frame at once.
    pub chunk: usize,
    /// Delay between those pieces.
    pub chunk_delay: Duration,
    pub ping_interval: Option<Duration>,
    pub silence_limit: Option<Duration>,
    pub start_timeout: Option<Duration>,
}

/// A daemon whose reply to each inbound frame is `handler`'s return value.
pub fn scripted_daemon<F>(timing: Timing, handler: F) -> Harness
where
    F: FnMut(&Received) -> Vec<Action> + Send + 'static,
{
    let record: Record = Arc::new(Mutex::new(Vec::new()));
    let daemon_record = Arc::clone(&record);
    let handler = Arc::new(Mutex::new(handler));
    let launch: Arc<dyn Fn(Vec<String>) -> DuplexDaemon + Send + Sync> =
        Arc::new(move |args: Vec<String>| {
            // `serve --token <hex>`: the daemon must echo the token in its sync line.
            let token = args.last().cloned().unwrap_or_default();
            let (client_stdin, mut daemon_stdin) = tokio::io::duplex(256 * 1024);
            let (mut daemon_stdout, client_stdout) = tokio::io::duplex(256 * 1024);
            let (mut daemon_stderr, client_stderr) = tokio::io::duplex(8192);
            let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<i32>();
            let record = Arc::clone(&daemon_record);
            let handler = Arc::clone(&handler);
            let chunk = timing.chunk;
            let chunk_delay = timing.chunk_delay;
            let noise = timing.sync_noise;
            tokio::spawn(async move {
                let _ = daemon_stderr.flush().await;
                if let Some(noise) = noise {
                    write_chunked(&mut daemon_stdout, noise.as_bytes(), chunk, chunk_delay).await;
                }
                write_chunked(
                    &mut daemon_stdout,
                    format!("PI-ENV {token}\n").as_bytes(),
                    chunk,
                    chunk_delay,
                )
                .await;
                let mut buffered: Vec<u8> = Vec::new();
                let mut read = [0u8; 8192];
                'stream: loop {
                    let count = match daemon_stdin.read(&mut read).await {
                        Ok(0) | Err(_) => break,
                        Ok(count) => count,
                    };
                    buffered.extend_from_slice(&read[..count]);
                    loop {
                        if buffered.len() < 4 {
                            continue 'stream;
                        }
                        let length = u32::from_be_bytes([
                            buffered[0],
                            buffered[1],
                            buffered[2],
                            buffered[3],
                        ]) as usize;
                        if buffered.len() < 4 + length {
                            continue 'stream;
                        }
                        let body: Vec<u8> = buffered[4..4 + length].to_vec();
                        buffered.drain(..4 + length);
                        let received = parse(&body, length);
                        record.lock().unwrap().push(received.clone());
                        let actions = {
                            let mut handler = handler.lock().unwrap();
                            handler(&received)
                        };
                        for action in actions {
                            match action {
                                Action::Frame(bytes) => {
                                    write_chunked(&mut daemon_stdout, &bytes, chunk, chunk_delay)
                                        .await;
                                }
                                Action::Stderr(text) => {
                                    write_chunked(
                                        &mut daemon_stderr,
                                        text.as_bytes(),
                                        0,
                                        chunk_delay,
                                    )
                                    .await;
                                }
                                Action::Exit(code) => {
                                    let _ = exit_tx.send(code);
                                    return;
                                }
                            }
                        }
                    }
                }
            });
            DuplexDaemon {
                stdin: client_stdin,
                stdout: client_stdout,
                stderr: client_stderr,
                exit: Some(exit_rx),
            }
        });
    Harness {
        record,
        command: CommandSource::Duplex(DuplexLaunch {
            launch,
            ping_interval: timing.ping_interval,
            silence_limit: timing.silence_limit,
            start_timeout: timing.start_timeout,
        }),
    }
}

async fn write_chunked(stream: &mut DuplexStream, bytes: &[u8], chunk: usize, delay: Duration) {
    if chunk == 0 {
        let _ = stream.write_all(bytes).await;
        let _ = stream.flush().await;
        return;
    }
    for piece in bytes.chunks(chunk) {
        let _ = stream.write_all(piece).await;
        let _ = stream.flush().await;
        tokio::time::sleep(delay).await;
    }
}

fn parse(body: &[u8], length: usize) -> Received {
    let type_ = body[0];
    let id = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as u64;
    let json_length = u32::from_be_bytes([body[5], body[6], body[7], body[8]]) as usize;
    let json = serde_json::from_slice(&body[9..9 + json_length]).unwrap_or(Value::Null);
    Received {
        type_,
        id,
        json,
        payload: body[9 + json_length..].to_vec(),
        length,
    }
}

impl Received {
    /// The frame as the `env_remote_env` fixture records it: the payload's length, and its bytes only
    /// when short, so a large payload need not be stored.
    pub fn wire_lengths(&self) -> Value {
        let mut wire = json!({
            "type": self.type_,
            "id": self.id,
            "json": self.json,
            "length": self.length,
            "payloadLength": self.payload.len(),
        });
        if self.payload.len() <= 32 {
            wire.as_object_mut()
                .unwrap()
                .insert("payloadHex".to_string(), json!(hex(&self.payload)));
        }
        wire
    }

    /// The frame as the oracle fixture records it: no arrival time, everything the wire carries.
    pub fn wire(&self) -> Value {
        json!({
            "type": self.type_,
            "id": self.id,
            "json": self.json,
            "payloadHex": hex(&self.payload),
            "length": self.length,
        })
    }
}

/// Lowercase hex, as `Buffer.toString("hex")` in the suite.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `hello`'s reply, the machine the suites script.
pub fn remote_info() -> Value {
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
        "features": ["process", "pty", "listFiles"],
    })
}

/// Wait until `record` holds at least `count` frames; panics after two seconds.
pub async fn wait_for_frames(record: &Record, count: usize) -> Vec<Received> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        {
            let frames = record.lock().unwrap();
            if frames.len() >= count {
                return frames.clone();
            }
        }
        if Instant::now() > deadline {
            panic!(
                "the daemon received {} frames, expected {count}",
                record.lock().unwrap().len()
            );
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// The recorded frames as the fixture holds them.
pub fn wire(frames: &[Received]) -> Vec<Value> {
    frames.iter().map(Received::wire).collect()
}

/// The recorded frames as a fixture that also records `payloadLength` holds them.
pub fn wire_lengths(frames: &[Received]) -> Vec<Value> {
    frames.iter().map(Received::wire_lengths).collect()
}

/// `tests/fixtures/<name>`, recorded from the original.
pub fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}
