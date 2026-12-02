// The pipe transport over a program a test starts itself.
//
// `PipeTransport` exists so a caller that already has a remote process can speak MCP's stdio framing
// over it. These tests spawn the fixture binary and drive it through a `McpPipe`, which is how an
// application wraps `@earendil-works/pi-env`'s `openProcess` in the original.

use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dpi_mcp::client::{ClientState, McpClient, McpClientOptions, McpRequestOptions};
use dpi_mcp::error::McpError;
use dpi_mcp::protocol::jsonrpc::{JsonRpcMessage, JsonRpcNotification};
use dpi_mcp::transports::pipe::{
    McpPipe, McpPipeHandlers, OpenFuture, PipeTransport, PipeTransportOptions,
};
use dpi_mcp::transports::stdio::{StdioTransport, StdioTransportOptions};
use dpi_mcp::transports::transport::{McpTransport, McpTransportSendOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{Notify, mpsc};

/// The fixture binary next to the test binary.
fn fixture_command() -> String {
    let mut path = std::env::current_exe().expect("test binary path");
    path.pop();
    path.pop();
    path.push("dpi-mcp-stdio-fixture");
    path.to_string_lossy().into_owned()
}

/// A `McpPipe` over a real child process: `write` hands bytes to a writer task that owns the child's
/// stdin, because the trait's methods are synchronous and a pipe write is not.
struct ProcessPipe {
    writes: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    child: Mutex<Option<Child>>,
    exited: Arc<AtomicBool>,
    exit_note: Arc<Notify>,
}

#[async_trait::async_trait]
impl McpPipe for ProcessPipe {
    fn write(&self, data: &[u8]) -> Result<(), McpError> {
        let writes = self.writes.lock().expect("writes");
        let Some(sender) = writes.as_ref() else {
            return Err(McpError::connection_closed());
        };
        sender
            .send(data.to_vec())
            .map_err(|_| McpError::connection_closed())
    }

    fn close_stdin(&self) -> Result<(), McpError> {
        // Dropping the sender ends the writer task, which drops the child's stdin.
        drop(self.writes.lock().expect("writes").take());
        Ok(())
    }

    fn close(&self) -> Result<(), McpError> {
        if let Some(child) = self.child.lock().expect("child").as_mut() {
            let _ = child.start_kill();
        }
        Ok(())
    }

    async fn exited(&self) -> Result<(), McpError> {
        if self.exited.load(Ordering::SeqCst) {
            return Ok(());
        }
        let notified = self.exit_note.notified();
        tokio::pin!(notified);
        // Register before re-checking, so an exit between the two cannot be missed.
        notified.as_mut().enable();
        if self.exited.load(Ordering::SeqCst) {
            return Ok(());
        }
        notified.await;
        Ok(())
    }
}

/// Open the fixture, wiring its output to the transport's handlers and its exit to `exited`.
fn open_fixture(handlers: McpPipeHandlers) -> OpenFuture {
    Box::pin(async move {
        let mut child = tokio::process::Command::new(fixture_command())
            .env("SPOKEN_PROTOCOL_VERSION", "2025-06-18")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| McpError::Io(error.to_string()))?;
        let stdin: Option<ChildStdin> = child.stdin.take();

        // One task writes what `McpPipe::write` is given, so writes keep their order.
        let (writes, mut queue) = mpsc::unbounded_channel::<Vec<u8>>();
        if let Some(mut stdin) = stdin {
            tokio::spawn(async move {
                while let Some(bytes) = queue.recv().await {
                    if stdin.write_all(&bytes).await.is_err() || stdin.flush().await.is_err() {
                        return;
                    }
                }
                // The queue ended: closing the handle is the first shutdown step.
                drop(stdin);
            });
        }
        if let Some(mut stdout) = child.stdout.take() {
            let handlers = handlers.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 4096];
                loop {
                    match stdout.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => handlers.stdout(&buffer[..read]),
                    }
                }
            });
        }
        if let Some(mut stderr) = child.stderr.take() {
            let handlers = handlers.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 4096];
                loop {
                    match stderr.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => handlers.stderr(&buffer[..read]),
                    }
                }
            });
        }

        let exited = Arc::new(AtomicBool::new(false));
        let exit_note = Arc::new(Notify::new());
        {
            let exited = Arc::clone(&exited);
            let exit_note = Arc::clone(&exit_note);
            tokio::spawn(async move {
                let _ = child.wait().await;
                exited.store(true, Ordering::SeqCst);
                exit_note.notify_waiters();
            });
        }
        let pipe: Arc<dyn McpPipe> = Arc::new(ProcessPipe {
            writes: Mutex::new(Some(writes)),
            child: Mutex::new(None),
            exited,
            exit_note,
        });
        Ok(pipe)
    })
}

/// A `PipeTransport` over the fixture, with its stderr captured.
fn transport() -> (Arc<PipeTransport>, Arc<Mutex<Vec<String>>>) {
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&stderr);
    let options = PipeTransportOptions {
        open: Arc::new(open_fixture),
        max_message_bytes: None,
        max_stderr_bytes: None,
        on_stderr: Some(Arc::new(move |chunk: &str| {
            sink.lock().expect("stderr").push(chunk.to_string());
        })),
        close_timeout_ms: Some(500),
    };
    (Arc::new(PipeTransport::new(options)), stderr)
}

#[tokio::test]
async fn a_full_handshake_and_tool_call_over_a_pipe() {
    let (transport, _stderr) = transport();
    let client = McpClient::new(McpClientOptions::new("pipe-test", "1.0.0"));
    let initialized = client
        .connect(Arc::clone(&transport) as Arc<dyn McpTransport>)
        .await
        .expect("initialize");
    assert_eq!(initialized.protocol_version, "2025-06-18");
    assert_eq!(client.connection_state(), ClientState::Connected);

    let tools = client
        .list_tools(&McpRequestOptions::default())
        .await
        .expect("tools/list");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), "echo");

    let mut arguments = serde_json::Map::new();
    arguments.insert("text".into(), "over a pipe".into());
    let result = client
        .call_tool("echo", Some(arguments), &McpRequestOptions::default())
        .await
        .expect("tools/call");
    assert_eq!(result.content.len(), 1);
    assert_eq!(
        result.content[0].to_value(),
        serde_json::json!({ "type": "text", "text": "over a pipe" })
    );

    client.close().await.expect("close");
    assert_eq!(client.connection_state(), ClientState::Closed);
}

#[tokio::test]
async fn many_round_trips_keep_their_order() {
    let (transport, _stderr) = transport();
    let client = McpClient::new(McpClientOptions::new("pipe-test", "1.0.0"));
    client
        .connect(Arc::clone(&transport) as Arc<dyn McpTransport>)
        .await
        .expect("initialize");
    for index in 0..5 {
        let mut arguments = serde_json::Map::new();
        arguments.insert("text".into(), format!("message {index}").into());
        let result = client
            .call_tool("echo", Some(arguments), &McpRequestOptions::default())
            .await
            .expect("tools/call");
        assert_eq!(
            result.content[0].to_value(),
            serde_json::json!({ "type": "text", "text": format!("message {index}") })
        );
    }
    client.close().await.expect("close");
}

#[tokio::test]
async fn sending_before_start_is_a_closed_connection() {
    let (transport, _stderr) = transport();
    let error = transport
        .send(
            JsonRpcMessage::Notification(JsonRpcNotification {
                method: "notifications/initialized".into(),
                params: None,
            }),
            McpTransportSendOptions::default(),
        )
        .await
        .expect_err("not started");
    assert!(error.is_connection_closed());
}

#[tokio::test]
async fn a_stdio_transport_reports_the_child_pid_and_closes_promptly() {
    // The same fixture through `StdioTransport`, which owns the process: closing it must not hang on
    // a server that exits when stdin closes.
    let transport = Arc::new(StdioTransport::new(StdioTransportOptions::new(
        fixture_command(),
    )));
    let client = McpClient::new(McpClientOptions::new("stdio-test", "1.0.0"));
    client
        .connect(Arc::clone(&transport) as Arc<dyn McpTransport>)
        .await
        .expect("initialize");
    assert!(transport.pid().is_some());
    let started = std::time::Instant::now();
    client.close().await.expect("close");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "close took {:?}",
        started.elapsed()
    );
}
