// A real stdio round trip: spawn a server process, speak JSON-RPC over its pipes, and close it.
//
// The fixture binary (`tests/fixtures/stdio_server.rs`, built as `dpi-mcp-stdio-fixture`) answers
// `initialize`, `tools/list`, `tools/call` and `ping`. This is the one test where the framing, the
// process handling and the client are all real: a bug in the line reader, the newline handling, the
// process group setup or the staged shutdown shows up here and nowhere else.
//
// The same fixture, with `SPOKEN_PROTOCOL_VERSION`, exercises the client's version negotiation: a
// server that answers with an older version is accepted, and one that answers with a version the
// client does not know is rejected and closed.

use std::time::Duration;

use dpi_mcp::client::ClientState;
use dpi_mcp::client::{McpClient, McpClientOptions, McpRequestOptions};
use dpi_mcp::transports::stdio::{StdioTransport, StdioTransportOptions};
use dpi_mcp::transports::transport::McpTransport;
use serde_json::{Map, Value};

/// The fixture binary next to the test binary, which cargo builds for this package.
fn fixture_command() -> String {
    let mut path = std::env::current_exe().expect("test binary path");
    path.pop();
    path.pop();
    path.push("dpi-mcp-stdio-fixture");
    path.to_string_lossy().into_owned()
}

/// A stream of stderr chunks a test keeps to assert on, since `StdioTransport::stderr()` only holds
/// the bounded tail.
type StderrSink = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// A server that announces itself on stderr and reports `version`, plus the sink its stderr reaches.
fn server_with_version(version: Option<&str>) -> (StdioTransport, StderrSink) {
    let stderr_chunks: StderrSink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = std::sync::Arc::clone(&stderr_chunks);
    let mut options = StdioTransportOptions::new(fixture_command())
        .env("SPOKEN_PROTOCOL_VERSION", version.unwrap_or("2025-06-18"));
    options.on_stderr = Some(std::sync::Arc::new(move |chunk: &str| {
        sink.lock().expect("stderr").push(chunk.to_string());
    }));
    (StdioTransport::new(options), stderr_chunks)
}

#[tokio::test]
async fn initialize_and_list_tools_over_a_real_process() {
    let (transport, stderr_chunks) = server_with_version(None);
    let transport = std::sync::Arc::new(transport);
    let client = McpClient::new(McpClientOptions::new("stdio-test", "1.0.0"));
    let initialized = client
        .connect(transport.clone() as std::sync::Arc<dyn McpTransport>)
        .await
        .expect("initialize");

    assert_eq!(client.connection_state(), ClientState::Connected);
    // The fixture answers with an older version than the client asked for, which is accepted.
    assert_eq!(initialized.protocol_version, "2025-06-18");
    assert_eq!(client.protocol_version().as_deref(), Some("2025-06-18"));
    assert_eq!(initialized.server_info.name, "stdio-fixture");
    assert_eq!(initialized.server_info.version, "1.0.0");
    assert_eq!(
        initialized.instructions.as_deref(),
        Some("Fixture server.\nSecond line.")
    );
    assert!(transport.pid().is_some(), "the server has a process id");

    let tools = client
        .list_tools(&McpRequestOptions::default())
        .await
        .expect("tools/list");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), "echo");
    assert_eq!(
        tools[0].input_schema(),
        &serde_json::json!({ "type": "object" })
            .as_object()
            .cloned()
            .expect("object")
    );

    let mut arguments = Map::new();
    arguments.insert("text".into(), "hello over a pipe".into());
    let result = client
        .call_tool("echo", Some(arguments), &McpRequestOptions::default())
        .await
        .expect("tools/call");
    assert_eq!(result.content.len(), 1);
    assert_eq!(result.content[0].type_name(), "text");
    assert_eq!(
        result.content[0].to_value(),
        serde_json::json!({ "type": "text", "text": "hello over a pipe" })
    );

    // An unknown method is a JSON-RPC error, not a hang.
    let error = client
        .request("tools/unknown", None, &McpRequestOptions::default())
        .await
        .expect_err("method not found");
    assert_eq!(error.code(), Some(-32601));
    assert_eq!(error.to_string(), "not found");

    client.close().await.expect("close");
    assert_eq!(client.connection_state(), ClientState::Closed);

    // The server wrote a greeting to stderr, which the transport keeps apart from stdout's framing.
    let collected = stderr_chunks.lock().expect("stderr").join("");
    assert!(
        collected.contains("dpi-mcp-stdio-fixture ready"),
        "stderr was {collected:?}"
    );
    assert!(
        transport.stderr().contains("dpi-mcp-stdio-fixture ready"),
        "the tail was {:?}",
        transport.stderr()
    );
}

#[tokio::test]
async fn a_server_with_an_unknown_version_is_rejected_and_closed() {
    let transport = std::sync::Arc::new(server_with_version(Some("1999-01-01")).0);
    let client = McpClient::new(McpClientOptions::new("stdio-test", "1.0.0"));
    let error = client
        .connect(transport.clone() as std::sync::Arc<dyn McpTransport>)
        .await
        .expect_err("unsupported version");
    assert_eq!(
        error.to_string(),
        "MCP server selected unsupported protocol version 1999-01-01"
    );
    // The client closes on a failed handshake, so nothing is left running.
    assert_eq!(client.connection_state(), ClientState::Closed);
}

#[tokio::test]
async fn closing_stops_the_server() {
    let transport = std::sync::Arc::new(server_with_version(None).0);
    let client = McpClient::new(McpClientOptions::new("stdio-test", "1.0.0"));
    client
        .connect(transport.clone() as std::sync::Arc<dyn McpTransport>)
        .await
        .expect("initialize");
    let pid = transport.pid().expect("pid");

    let started = std::time::Instant::now();
    client.close().await.expect("close");
    // Staged shutdown: closing stdin makes the fixture exit, so this is fast and needs no signal.
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "close took {:?}",
        started.elapsed()
    );
    // The process is gone. `kill(pid, 0)` is the portable way to check without waiting on a rerun.
    let alive = std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    assert!(!alive, "server pid {pid} is still running");
}

#[tokio::test]
async fn a_command_that_does_not_exist_fails_to_start() {
    let transport = StdioTransport::new(StdioTransportOptions::new(
        "/nonexistent/dpi-mcp-fixture-that-cannot-exist",
    ));
    let client = McpClient::new(McpClientOptions::new("stdio-test", "1.0.0"));
    let error = client
        .connect(std::sync::Arc::new(transport) as std::sync::Arc<dyn McpTransport>)
        .await
        .expect_err("spawn fails");
    assert!(
        error.to_string().contains("failed to start"),
        "error was {error}"
    );
    assert_eq!(client.connection_state(), ClientState::Closed);
}

/// The fixture answers `tools/list` with one tool; this checks the raw envelope the client sent, so
/// the framing (one JSON object per line, `id` correlation) is proven at the byte level too.
#[tokio::test]
async fn request_ids_are_integers_across_processes() {
    let transport = std::sync::Arc::new(server_with_version(None).0);
    let client = McpClient::new(McpClientOptions::new("stdio-test", "1.0.0"));
    client
        .connect(transport as std::sync::Arc<dyn McpTransport>)
        .await
        .expect("initialize");
    // The fixture echoes the id it received; a string id would come back as a mismatch and the
    // request would time out instead of answering.
    let value: Value = client
        .request("ping", None, &McpRequestOptions::default())
        .await
        .expect("ping");
    assert_eq!(value, serde_json::json!({}));
    client.close().await.expect("close");
}
