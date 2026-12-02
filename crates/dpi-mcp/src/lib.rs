//! A standalone Model Context Protocol client, ported from `@earendil-works/pi-mcp`.
//!
//! The package is a client, not a server: it owns one connection, runs the `initialize` handshake,
//! correlates requests and responses by id, dispatches notifications, cancels requests, and offers
//! protocol-level helpers (`tools/list` with pagination, `tools/call`, `resources/*`). Transports own
//! framing and I/O.
//!
//! ## Async, and why tokio
//!
//! This is the first crate in the workspace that needs an async runtime. An MCP client is
//! request/response over a channel whose replies arrive on a different task than the caller: a stdio
//! server's stdout is read by a task that must not block the caller awaiting `tools/call`, and an SSE
//! response stream has to be consumed while other requests continue. Node's event loop gives the
//! original that for free; in Rust it needs a runtime with a reactor and a timer.
//!
//! tokio is that runtime. The crate uses its `rt`, `sync`, `time`, `io-util`, `process` and `net`
//! primitives and never starts a runtime of its own: a caller must enter one (`#[tokio::main]`, or
//! `Runtime::new()`) before calling the async API. The workspace has no other async runtime, so a
//! second one would be a second reactor for no benefit.
//!
//! The alternative was a blocking client with one thread per connection and one per request. It would
//! have avoided the runtime but could not express the Streamable HTTP transport, where a POST's SSE
//! body must be read while other requests proceed, without the same machinery.
//!
//! ## Shape of the port
//!
//! The original's mutable per-client state (pending requests, listeners, the transport) is one `Arc`
//! here, because transport listeners call into the client from another task while a caller awaits a
//! different method. Errors are one enum with a variant per original `Error` subclass, so
//! `instanceof` becomes a match and the messages stay identical to the strings callers already match
//! on.
//!
//! Wire types mirror the JSON exactly. Field order is part of that: `serde_json::to_value` preserves
//! declaration order, so an envelope serializes the way the original's object literal does, and
//! [`js_json::stringify`] reproduces `JSON.stringify` for anything a model reads.

//! No `unsafe`, except the single `kill(2)` call that shuts a stdio server's process group down
//! (`transports/stdio.rs` documents it). It is denied crate-wide rather than forbidden so that one
//! call site can be allowed with a comment, instead of hiding the whole module from the lint.
#![deny(unsafe_code)]

/// Cancellation: `AbortController`/`AbortSignal` over a `watch` channel.
pub mod abort;
/// Bearer tokens for the HTTP transport, and the provider that refreshes them.
pub mod auth;
/// The transport-neutral client: handshake, correlation, notifications, cancellation.
pub mod client;
/// The shared `mcpServers` configuration shape and its validation.
pub mod config;
/// The error shapes an MCP client, transport or OAuth flow reports.
pub mod error;
/// The `fetch` contract the HTTP transport talks to, and JavaScript-like headers.
pub mod http;
/// An MCP tool's input schema in the shape LLM tool APIs accept.
pub mod input_schema;
/// `JSON.stringify`, which MCP's wire format and model-facing text both need.
pub mod js_json;
/// `Number.prototype.toFixed`, for the byte sizes in model-facing text.
pub mod js_number;
/// JavaScript string semantics (`trim`, `split("\n", 1)`).
pub mod js_string;
/// An MCP result converted to the content dpi's coding agent shows a model.
pub mod model_content;
/// Tool names, namespaces and server summaries as models see them.
pub mod naming;
/// OAuth for protected MCP servers: discovery, PKCE, tokens, refresh.
pub mod oauth;
/// The size limit on model-facing text, cut in the middle like Codex.
pub mod output_limit;
/// MCP's wire protocol: JSON-RPC envelopes, protocol types, content blocks.
pub mod protocol;
/// A tool's output schema for programs that receive the whole result.
pub mod result_schema;
/// Transports that speak MCP's JSON-RPC over some channel.
pub mod transports;

/// A `McpFetch` backed by reqwest, in the `http` feature.
#[cfg(feature = "http")]
pub mod fetch_reqwest;

pub use abort::{AbortController, AbortSignal};
pub use auth::{AuthProvider, StaticToken, UnauthorizedContext};
pub use client::{
    CallbackGuard, ClientState, CloseListener, ErrorListener, FnRequestHandler, HandlerGuard,
    McpClient, McpClientOptions, McpRequestOptions, NotificationListener, RequestHandler,
};
pub use config::{
    McpServerConfigOptions, McpServerConfigResult, is_mcp_server_override,
    validate_mcp_server_config,
};
pub use error::{McpError, OAuthError};
pub use http::{BodyStream, HeaderMap, McpFetch, McpHttpRequest, McpHttpResponse, NoFetch};
pub use input_schema::{normalize_mcp_input_schema, normalize_mcp_input_schema_value};
pub use js_json::stringify;
pub use model_content::{
    McpModelContentOptions, format_size, is_text_mime_type, to_mcp_model_content,
};
pub use naming::{create_mcp_tool_name, mcp_namespace, mcp_server_summary, mcp_tool_name};
pub use output_limit::{
    LimitedMcpContent, MCP_OUTPUT_MAX_BYTES, McpOutputSaver, MiddleTruncation, SavedData,
    limit_mcp_content, truncate_middle,
};
pub use protocol::content::{
    BlobResourceContents, ContentAnnotations, ContentBlock, EmbeddedResource, LlmContent,
    TextResourceContents, block_to_llm_content, parse_content_blocks, to_llm_content,
};
pub use protocol::jsonrpc::{
    JsonRpcErrorObject, JsonRpcErrorResponse, JsonRpcId, JsonRpcMessage, JsonRpcNotification,
    JsonRpcRequest, JsonRpcResponse, JsonRpcSuccessResponse, codes, parse_json_rpc_message,
    parse_json_rpc_text,
};
pub use protocol::types::{
    CallToolResult, ClientCapabilities, Implementation, InitializeParams, InitializeResult,
    LATEST_PROTOCOL_VERSION, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult,
    ProgressNotification, ReadResourceResult, Resource, ResourceContents, ResourceTemplate, Root,
    SUPPORTED_PROTOCOL_VERSIONS, ServerCapabilities, Tool, ToolAnnotations,
    validate_initialize_result,
};
pub use result_schema::create_mcp_result_schema;
pub use transports::in_memory::{InMemoryTransport, create_in_memory_transport_pair};
pub use transports::lines::{JsonRpcLineReader, JsonRpcLineReaderOptions};
pub use transports::pipe::{McpPipe, McpPipeHandlers, PipeTransport, PipeTransportOptions};
pub use transports::sse::{ConsumeSseOptions, SseEvent, consume_sse_stream};
pub use transports::stdio::{StdioTransport, StdioTransportOptions};
pub use transports::streamable_http::{
    StreamableHttpReconnectOptions, StreamableHttpTransport, StreamableHttpTransportOptions,
};
pub use transports::transport::{
    DEFAULT_MAX_MESSAGE_BYTES, ListenerGuard, McpTransport, McpTransportSendOptions,
    TransportCloseListener, TransportErrorListener, TransportEvents, TransportMessageListener,
};
