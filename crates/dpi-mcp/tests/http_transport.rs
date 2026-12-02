// The Streamable HTTP transport against a scripted server, and the SSE parser through it.
//
// The transport talks to `McpFetch`, so these tests run a real HTTP exchange's shape - status,
// headers, streaming body - with no sockets, no TLS and no test server. What they check is the part
// a reimplementation gets wrong: the exact request headers (both content types in `Accept`, the
// session id and protocol version echoed on later requests, the bearer token), the three response
// shapes (JSON inline, SSE stream, 202 with no reply), session capture, and the failure codes.

use std::sync::{Arc, Mutex};

use dpi_mcp::auth::{AuthProvider, StaticToken, UnauthorizedContext};
use dpi_mcp::error::McpError;
use dpi_mcp::http::{HeaderMap, McpFetch, McpHttpRequest, McpHttpResponse};
use dpi_mcp::protocol::jsonrpc::{
    JsonRpcId, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, parse_json_rpc_message,
};
use dpi_mcp::transports::streamable_http::{
    StreamableHttpReconnectOptions, StreamableHttpTransport, StreamableHttpTransportOptions,
};
use dpi_mcp::transports::transport::{McpTransport, McpTransportSendOptions};
use serde_json::json;

/// One request the transport made, as the test sees it.
#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    url: String,
    headers: HeaderMap,
    body: Option<serde_json::Value>,
}

/// A scripted `fetch`: each call takes the next response, and every request is recorded.
struct ScriptedFetch {
    responses: Mutex<Vec<Box<dyn FnOnce() -> ResponseSpec + Send>>>,
    requests: Mutex<Vec<Recorded>>,
}

/// A response the scripted fetch returns.
enum ResponseSpec {
    Status {
        status: u16,
        headers: Vec<(&'static str, &'static str)>,
        body: Vec<u8>,
    },
    Stream {
        status: u16,
        headers: Vec<(&'static str, &'static str)>,
        chunks: Vec<String>,
    },
}

impl ScriptedFetch {
    fn new(responses: Vec<ResponseSpec>) -> Arc<Self> {
        let mut queue = Vec::new();
        for response in responses {
            queue.push(Box::new(move || response) as Box<dyn FnOnce() -> ResponseSpec + Send>);
        }
        Arc::new(Self {
            responses: Mutex::new(queue),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().expect("requests").clone()
    }
}

#[async_trait::async_trait]
impl McpFetch for ScriptedFetch {
    async fn fetch(&self, request: McpHttpRequest) -> Result<McpHttpResponse, McpError> {
        let body = request
            .body
            .as_ref()
            .and_then(|bytes| serde_json::from_slice(bytes).ok());
        self.requests.lock().expect("requests").push(Recorded {
            method: request.method.to_string(),
            url: request.url.to_string(),
            headers: request.headers.clone(),
            body,
        });
        let next = {
            let mut queue = self.responses.lock().expect("responses");
            if queue.is_empty() {
                return Err(McpError::Io("scripted fetch ran out of responses".into()));
            }
            queue.remove(0)
        };
        let spec = next();
        match spec {
            ResponseSpec::Status {
                status,
                headers,
                body,
            } => {
                let (sender, receiver) = tokio::sync::mpsc::channel(4);
                if !body.is_empty() {
                    sender.send(Ok(body)).await.expect("queued");
                }
                drop(sender);
                Ok(McpHttpResponse {
                    status,
                    headers: HeaderMap::from_pairs(headers),
                    body: Some(receiver),
                })
            }
            ResponseSpec::Stream {
                status,
                headers,
                chunks,
            } => {
                let (sender, receiver) = tokio::sync::mpsc::channel(chunks.len().max(1));
                for chunk in chunks {
                    sender.send(Ok(chunk.into_bytes())).await.expect("queued");
                }
                drop(sender);
                Ok(McpHttpResponse {
                    status,
                    headers: HeaderMap::from_pairs(headers),
                    body: Some(receiver),
                })
            }
        }
    }
}

fn transport(
    fetch: Arc<ScriptedFetch>,
    auth: Option<Arc<dyn AuthProvider>>,
) -> StreamableHttpTransport {
    let mut options = StreamableHttpTransportOptions::new(
        url::Url::parse("https://mcp.example/mcp").expect("url"),
        fetch as Arc<dyn McpFetch>,
    );
    options.open_get_stream = false;
    options.auth_provider = auth;
    options.reconnect = StreamableHttpReconnectOptions {
        initial_delay_ms: Some(1),
        max_delay_ms: Some(2),
        max_retries: Some(1),
    };
    StreamableHttpTransport::new(options)
}

fn request(id: i64, method: &str, params: Option<serde_json::Value>) -> JsonRpcMessage {
    JsonRpcMessage::Request(JsonRpcRequest {
        id: JsonRpcId::from(id),
        method: method.to_string(),
        params: params.map(|value| dpi_mcp::js_json::Json::from_value(&value)),
    })
}

fn notification(method: &str) -> JsonRpcMessage {
    JsonRpcMessage::Notification(JsonRpcNotification {
        method: method.to_string(),
        params: None,
    })
}

/// Collect messages the transport emits, so a test can wait for one.
fn collect(transport: &StreamableHttpTransport) -> Arc<Mutex<Vec<Value>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    std::mem::forget(transport.on_message(Arc::new(move |message| {
        sink.lock().expect("messages").push(message.to_value());
    })));
    seen
}

use serde_json::Value;

#[tokio::test]
async fn a_request_posts_the_required_headers_and_reads_a_json_reply() {
    let fetch = ScriptedFetch::new(vec![ResponseSpec::Status {
        status: 200,
        headers: vec![
            ("content-type", "application/json"),
            ("mcp-session-id", "session-1"),
        ],
        body: br#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#.to_vec(),
    }]);
    let transport = transport(Arc::clone(&fetch), None);
    transport.start().await.expect("start");
    transport.set_protocol_version("2025-11-25");
    let seen = collect(&transport);

    transport
        .send(
            request(
                1,
                "initialize",
                Some(json!({"protocolVersion": "2025-11-25"})),
            ),
            McpTransportSendOptions::default(),
        )
        .await
        .expect("send");
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let requests = fetch.requests();
    assert_eq!(requests.len(), 1);
    let posted = &requests[0];
    assert_eq!(posted.method, "POST");
    assert_eq!(posted.url, "https://mcp.example/mcp");
    assert_eq!(
        posted.headers.get("accept"),
        Some("application/json, text/event-stream")
    );
    assert_eq!(posted.headers.get("content-type"), Some("application/json"));
    assert_eq!(
        posted.body.as_ref().expect("body"),
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" },
        })
    );
    assert_eq!(transport.session_id().as_deref(), Some("session-1"));
    let seen = seen.lock().expect("messages");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["id"], json!(1));
}

#[tokio::test]
async fn later_requests_echo_the_session_protocol_version_and_token() {
    let fetch = ScriptedFetch::new(vec![
        ResponseSpec::Status {
            status: 200,
            headers: vec![
                ("content-type", "application/json"),
                ("mcp-session-id", "session-7"),
            ],
            body: br#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_vec(),
        },
        ResponseSpec::Status {
            status: 200,
            headers: vec![("content-type", "application/json")],
            body: br#"{"jsonrpc":"2.0","id":2,"result":{}}"#.to_vec(),
        },
    ]);
    let transport = transport(
        Arc::clone(&fetch),
        Some(Arc::new(StaticToken(Some("token-1".into())))),
    );
    transport.start().await.expect("start");
    transport.set_protocol_version("2025-06-18");
    transport
        .send(
            request(1, "initialize", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect("first");
    transport
        .send(
            request(2, "tools/list", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect("second");

    let requests = fetch.requests();
    // The session id arrives with the first reply, so it is on the second request only.
    assert_eq!(requests[0].headers.get("mcp-session-id"), None);
    assert_eq!(
        requests[0].headers.get("authorization"),
        Some("Bearer token-1")
    );
    assert_eq!(
        requests[0].headers.get("mcp-protocol-version"),
        Some("2025-06-18")
    );
    assert_eq!(requests[1].headers.get("mcp-session-id"), Some("session-7"));
    assert_eq!(
        requests[1].headers.get("authorization"),
        Some("Bearer token-1")
    );
}

#[tokio::test]
async fn a_notification_is_acknowledged_with_no_reply() {
    let fetch = ScriptedFetch::new(vec![ResponseSpec::Status {
        status: 202,
        headers: vec![],
        body: Vec::new(),
    }]);
    let transport = transport(Arc::clone(&fetch), None);
    transport.start().await.expect("start");
    let seen = collect(&transport);
    transport
        .send(
            notification("notifications/initialized"),
            McpTransportSendOptions::default(),
        )
        .await
        .expect("send");
    assert_eq!(fetch.requests().len(), 1);
    assert!(seen.lock().expect("messages").is_empty());
}

#[tokio::test]
async fn an_sse_reply_is_read_until_the_response_arrives() {
    let fetch = ScriptedFetch::new(vec![ResponseSpec::Stream {
        status: 200,
        headers: vec![("content-type", "text/event-stream; charset=utf-8")],
        chunks: vec![
            "id: 1\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"level\":\"info\"}}\n\n".into(),
            "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"tools\":[]}}\n\n".into(),
        ],
    }]);
    let transport = transport(Arc::clone(&fetch), None);
    transport.start().await.expect("start");
    let seen = collect(&transport);
    transport
        .send(
            request(3, "tools/list", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect("send");
    // The stream is consumed on a task, so the test waits for both messages.
    for _ in 0..50 {
        if seen.lock().expect("messages").len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let messages = seen.lock().expect("messages").clone();
    assert_eq!(messages.len(), 2, "messages were {messages:?}");
    assert_eq!(messages[0]["method"], json!("notifications/message"));
    assert_eq!(messages[1]["id"], json!(3));
}

#[tokio::test]
async fn a_202_for_a_request_is_an_error_naming_the_method() {
    let fetch = ScriptedFetch::new(vec![ResponseSpec::Status {
        status: 202,
        headers: vec![],
        body: Vec::new(),
    }]);
    let transport = transport(fetch, None);
    transport.start().await.expect("start");
    let error = transport
        .send(
            request(1, "tools/call", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect_err("accepted without a response");
    assert_eq!(
        error.to_string(),
        "MCP server accepted request tools/call without a response"
    );
}

#[tokio::test]
async fn a_401_becomes_an_auth_required_error_with_the_challenge() {
    let fetch = ScriptedFetch::new(vec![ResponseSpec::Status {
        status: 401,
        headers: vec![(
            "www-authenticate",
            "Bearer resource_metadata=\"https://mcp.example/.well-known/oauth-protected-resource\"",
        )],
        body: b"unauthorized".to_vec(),
    }]);
    let transport = transport(fetch, None);
    transport.start().await.expect("start");
    let error = transport
        .send(
            request(1, "tools/list", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect_err("unauthorized");
    match error {
        McpError::AuthRequired {
            body,
            www_authenticate,
        } => {
            assert_eq!(body, "unauthorized");
            assert!(
                www_authenticate
                    .expect("challenge")
                    .contains("resource_metadata")
            );
        }
        other => panic!("expected an auth-required error, got {other:?}"),
    }
}

#[tokio::test]
async fn a_404_with_a_session_is_a_session_expired_error() {
    let fetch = ScriptedFetch::new(vec![
        ResponseSpec::Status {
            status: 200,
            headers: vec![
                ("content-type", "application/json"),
                ("mcp-session-id", "session-9"),
            ],
            body: br#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_vec(),
        },
        ResponseSpec::Status {
            status: 404,
            headers: vec![("content-type", "text/plain")],
            body: b"gone".to_vec(),
        },
    ]);
    let transport = transport(fetch, None);
    transport.start().await.expect("start");
    transport
        .send(
            request(1, "initialize", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect("first");
    let error = transport
        .send(
            request(2, "tools/list", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect_err("expired");
    assert!(matches!(error, McpError::SessionExpired { .. }));
    assert_eq!(error.to_string(), "MCP session expired");
}

#[tokio::test]
async fn an_error_body_is_excerpted_into_the_message() {
    let fetch = ScriptedFetch::new(vec![ResponseSpec::Status {
        status: 500,
        headers: vec![("content-type", "text/plain")],
        body: format!("  {}  ", "x".repeat(600)).into_bytes(),
    }]);
    let transport = transport(fetch, None);
    transport.start().await.expect("start");
    let error = transport
        .send(
            request(1, "tools/list", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect_err("server error");
    let message = error.to_string();
    assert!(message.starts_with("MCP HTTP request failed with status 500: xxx"));
    assert!(message.ends_with("..."));
    assert_eq!(
        message.chars().count(),
        "MCP HTTP request failed with status 500: ".chars().count() + 500
    );
}

#[tokio::test]
async fn an_unsupported_content_type_is_reported_by_name() {
    let fetch = ScriptedFetch::new(vec![ResponseSpec::Status {
        status: 200,
        headers: vec![("content-type", "text/plain")],
        body: b"hello".to_vec(),
    }]);
    let transport = transport(fetch, None);
    transport.start().await.expect("start");
    let error = transport
        .send(
            request(1, "tools/list", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect_err("unsupported");
    assert_eq!(
        error.to_string(),
        "Unsupported MCP response content type: text/plain"
    );
}

#[tokio::test]
async fn an_array_body_yields_every_message_in_it() {
    let fetch = ScriptedFetch::new(vec![ResponseSpec::Status {
        status: 200,
        headers: vec![("content-type", "application/json")],
        body: br#"[{"jsonrpc":"2.0","id":1,"result":{}},{"jsonrpc":"2.0","method":"notifications/x"}]"#.to_vec(),
    }]);
    let transport = transport(fetch, None);
    transport.start().await.expect("start");
    let seen = collect(&transport);
    transport
        .send(
            request(1, "tools/list", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect("send");
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let messages = seen.lock().expect("messages").clone();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1]["method"], json!("notifications/x"));
}

#[tokio::test]
async fn close_deletes_the_session_and_closes_once() {
    let fetch = ScriptedFetch::new(vec![
        ResponseSpec::Status {
            status: 200,
            headers: vec![
                ("content-type", "application/json"),
                ("mcp-session-id", "session-3"),
            ],
            body: br#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_vec(),
        },
        ResponseSpec::Status {
            status: 200,
            headers: vec![],
            body: Vec::new(),
        },
    ]);
    let transport = transport(
        Arc::clone(&fetch),
        Some(Arc::new(StaticToken(Some("t".into())))),
    );
    transport.start().await.expect("start");
    transport
        .send(
            request(1, "initialize", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect("initialize");
    let closes = Arc::new(Mutex::new(0));
    {
        let closes = Arc::clone(&closes);
        std::mem::forget(transport.on_close(Arc::new(move || {
            *closes.lock().expect("closes") += 1;
        })));
    }
    transport.close().await.expect("close");
    transport.close().await.expect("close again");

    let requests = fetch.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].method, "DELETE");
    assert_eq!(requests[1].headers.get("mcp-session-id"), Some("session-3"));
    assert_eq!(requests[1].headers.get("authorization"), Some("Bearer t"));
    assert_eq!(*closes.lock().expect("closes"), 1);
    // A closed transport refuses to send, as the original's `McpConnectionClosedError` does.
    let error = transport
        .send(
            request(2, "tools/list", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect_err("closed");
    assert!(error.is_connection_closed());
}

/// A provider that rejects the first token and accepts the second, like a refresh.
struct RefreshingProvider {
    calls: Mutex<u32>,
}

#[async_trait::async_trait]
impl AuthProvider for RefreshingProvider {
    async fn token(&self) -> Result<Option<String>, McpError> {
        let mut calls = self.calls.lock().expect("calls");
        *calls += 1;
        Ok(Some(if *calls == 1 {
            "old".into()
        } else {
            "new".into()
        }))
    }

    async fn on_unauthorized(&self, context: UnauthorizedContext) -> Result<(), McpError> {
        assert_eq!(context.status, 401);
        assert_eq!(context.token.as_deref(), Some("old"));
        Ok(())
    }
}

#[tokio::test]
async fn a_401_is_handed_to_the_provider_and_retried_once() {
    let fetch = ScriptedFetch::new(vec![
        ResponseSpec::Status {
            status: 401,
            headers: vec![("www-authenticate", "Bearer realm=\"mcp\"")],
            body: b"unauthorized".to_vec(),
        },
        ResponseSpec::Status {
            status: 200,
            headers: vec![("content-type", "application/json")],
            body: br#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_vec(),
        },
    ]);
    let provider = Arc::new(RefreshingProvider {
        calls: Mutex::new(0),
    });
    let transport = transport(Arc::clone(&fetch), Some(provider));
    transport.start().await.expect("start");
    transport
        .send(
            request(1, "tools/list", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect("retried");

    let requests = fetch.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].headers.get("authorization"), Some("Bearer old"));
    assert_eq!(requests[1].headers.get("authorization"), Some("Bearer new"));
}

#[tokio::test]
async fn a_json_body_over_the_limit_is_rejected() {
    let fetch = ScriptedFetch::new(vec![ResponseSpec::Status {
        status: 200,
        headers: vec![("content-type", "application/json")],
        body: format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"x":"{}"}}}}"#,
            "y".repeat(64)
        )
        .into_bytes(),
    }]);
    let mut options = StreamableHttpTransportOptions::new(
        url::Url::parse("https://mcp.example/mcp").expect("url"),
        fetch as Arc<dyn McpFetch>,
    );
    options.open_get_stream = false;
    options.max_message_bytes = Some(32);
    let transport = StreamableHttpTransport::new(options);
    transport.start().await.expect("start");
    let error = transport
        .send(
            request(1, "tools/list", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect_err("too large");
    assert_eq!(error.to_string(), "MCP JSON response exceeds 32 bytes");
}

#[tokio::test]
async fn a_dropped_response_stream_becomes_an_internal_error_for_the_request() {
    // The stream ends without the reply and carries no event id, so there is nothing to resume.
    let fetch = ScriptedFetch::new(vec![ResponseSpec::Stream {
        status: 200,
        headers: vec![("content-type", "text/event-stream")],
        chunks: vec!["/noop\n\n".into()],
    }]);
    let transport = transport(fetch, None);
    transport.start().await.expect("start");
    let seen = collect(&transport);
    transport
        .send(
            request(9, "tools/call", None),
            McpTransportSendOptions::default(),
        )
        .await
        .expect("send");
    for _ in 0..50 {
        if !seen.lock().expect("messages").is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let messages = seen.lock().expect("messages").clone();
    assert_eq!(messages.len(), 1, "messages were {messages:?}");
    assert_eq!(messages[0]["id"], json!(9));
    assert_eq!(messages[0]["error"]["code"], json!(-32603));
    assert_eq!(
        messages[0]["error"]["message"],
        json!("MCP response stream failed: stream ended without a response")
    );
}

#[test]
fn a_json_message_parses_from_a_line() {
    let message = parse_json_rpc_message(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "result": {},
    }))
    .expect("message");
    assert!(matches!(message, JsonRpcMessage::Response(_)));
}
