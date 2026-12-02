// Differential tests for the MCP client and every pure helper, against the original library.
//
// `tools/suites/mcp.mjs` runs the real `McpClient` over the package's in-memory transport and
// records what it emitted for each scripted case. The fixture carries the experiment itself -
// client options, the server's answers per method, the steps to run - so this test replays the same
// script through the port instead of keeping a second copy of the scenario. A disagreement in a
// JSON-RPC envelope, an error message, a truncated string or a hash suffix fails here.
//
// Cases whose original is asynchronous by nature (a timeout measured in milliseconds, a
// cancellation delivered as a notification) are compared as observable behaviour: the envelopes in
// order, each step's result or error, and the notification dispatch.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dpi_mcp::abort::AbortSignal;
use dpi_mcp::client::{
    McpClient, McpClientOptions, McpRequestOptions, NotificationListener, RequestHandler,
};
use dpi_mcp::config::{McpServerConfigOptions, validate_mcp_server_config};
use dpi_mcp::error::McpError;
use dpi_mcp::input_schema::normalize_mcp_input_schema_value;
use dpi_mcp::js_json::Json;
use dpi_mcp::js_json::stringify;
use dpi_mcp::model_content::{McpModelContentOptions, to_mcp_model_content};
use dpi_mcp::naming::{create_mcp_tool_name, mcp_namespace, mcp_server_summary};
use dpi_mcp::output_limit::{MCP_OUTPUT_MAX_BYTES, McpOutputSaver, SavedData, limit_mcp_content};
use dpi_mcp::protocol::content::{LlmContent, parse_content_blocks, to_llm_content};
use dpi_mcp::protocol::types::{ClientCapabilities, Root};
use dpi_mcp::result_schema::create_mcp_result_schema;
use dpi_mcp::transports::in_memory::{InMemoryTransportPair, create_in_memory_transport_pair};
use dpi_mcp::transports::transport::{McpTransport, McpTransportSendOptions};
use serde_json::{Map, Value, json};

fn fixture() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mcp.json");
    let text = std::fs::read_to_string(path).expect("read mcp.json");
    serde_json::from_str(&text).expect("parse mcp.json")
}

/// The name the original's error class carries.
fn error_name(error: &McpError) -> &'static str {
    match error {
        McpError::Protocol { .. } => "McpError",
        McpError::ConnectionClosed(_) => "McpConnectionClosedError",
        McpError::Timeout { .. } => "McpTimeoutError",
        McpError::Abort(_) => "AbortError",
        McpError::Http { .. } => "McpHttpError",
        McpError::AuthRequired { .. } => "McpAuthRequiredError",
        McpError::SessionExpired { .. } => "McpSessionExpiredError",
        McpError::OAuth(_) => "OAuthError",
        McpError::Transport(_) | McpError::Io(_) => "Error",
    }
}

/// An error as the fixture records it: name, message, JSON-RPC code, and data when there is some.
fn error_value(error: &McpError) -> Value {
    let mut object = Map::new();
    object.insert("name".into(), error_name(error).into());
    object.insert("message".into(), error.to_string().into());
    if let Some(code) = error.code() {
        object.insert("code".into(), code.into());
    }
    if let Some(data) = error.data() {
        object.insert("data".into(), data.clone());
    }
    Value::Object(object)
}

/// `{ result }` for a success, `{ error }` for a failure, as the fixture's steps record them.
fn step_outcome(result: Result<Value, McpError>) -> Map<String, Value> {
    let mut object = Map::new();
    match result {
        Ok(value) => {
            object.insert("result".into(), value);
        }
        Err(error) => {
            object.insert("error".into(), error_value(&error));
        }
    }
    object
}

/// One scripted answer: a result, an error, or silence, plus notifications sent before it.
#[derive(Clone, Debug, Default)]
struct Answer {
    emit: Vec<(String, Option<Value>)>,
    result: Option<Value>,
    error: Option<(i64, String, Option<Value>)>,
    pending: bool,
}

fn read_script(script: &Value) -> BTreeMap<String, Vec<Answer>> {
    let mut parsed = BTreeMap::new();
    let Some(object) = script.as_object() else {
        return parsed;
    };
    for (method, answers) in object {
        let mut list = Vec::new();
        for answer in answers.as_array().expect("answers are a list") {
            let mut entry = Answer {
                pending: answer
                    .get("pending")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                result: answer.get("result").cloned(),
                ..Answer::default()
            };
            if let Some(error) = answer.get("error") {
                entry.error = Some((
                    error["code"].as_i64().expect("code"),
                    error["message"].as_str().expect("message").to_string(),
                    error.get("data").cloned(),
                ));
            }
            for emission in answer
                .get("emit")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                entry.emit.push((
                    emission["method"].as_str().expect("method").to_string(),
                    emission.get("params").cloned(),
                ));
            }
            list.push(entry);
        }
        parsed.insert(method.clone(), list);
    }
    parsed
}

/// What a case needs recorded while it runs.
#[derive(Default)]
struct Recorder {
    messages: Mutex<Vec<Value>>,
    /// The wire text of each message, which is what the original's serializer emitted.
    lines: Mutex<Vec<String>>,
    /// What each listener saw, as text: the server's field order is part of the notification, and
    /// round-tripping through `Value` would sort it.
    notifications: Mutex<BTreeMap<String, Vec<String>>>,
    errors: Mutex<Vec<Value>>,
    progress: Mutex<Vec<Value>>,
    handler_calls: Mutex<Vec<Value>>,
}

/// A request handler scripted by the fixture: an answer, an error, or one that waits to be cancelled.
struct ScriptedHandler {
    method: String,
    result: Option<Value>,
    error: Option<String>,
    aborted: bool,
    recorder: Arc<Recorder>,
}

#[async_trait::async_trait]
impl RequestHandler for ScriptedHandler {
    async fn handle(&self, params: Option<&Value>, signal: AbortSignal) -> Result<Json, McpError> {
        self.recorder
            .handler_calls
            .lock()
            .expect("handler calls")
            .push(json!({ "method": self.method, "params": params.cloned() }));
        if self.aborted {
            signal.cancelled().await;
            return Err(McpError::transport(format!(
                "aborted: {}",
                signal.reason().unwrap_or_else(|| "cancelled".to_string())
            )));
        }
        match (&self.result, &self.error) {
            (_, Some(message)) => Err(McpError::transport(message.clone())),
            // The envelope's field order is what the server reads, so answers go out as `Json`.
            (Some(result), None) => Ok(Json::from_value(result)),
            (None, None) => Ok(Json::object([])),
        }
    }
}

/// Replay one fixture case and return what the port observably did.
async fn replay(case: &Value, listened: &[String]) -> Value {
    let recorder = Arc::new(Recorder::default());
    {
        let mut notifications = recorder.notifications.lock().expect("notifications");
        for method in listened {
            notifications.insert(method.clone(), Vec::new());
        }
    }
    let script = read_script(&case["script"]);
    let pair: InMemoryTransportPair = create_in_memory_transport_pair();

    // The scripted server: every request is answered from the script, in order per method.
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let cursors = Arc::new(Mutex::new(BTreeMap::<String, usize>::new()));
    // The guard must outlive the case: dropping it unsubscribes the scripted server.
    let _server_guard;
    {
        let recorder = Arc::clone(&recorder);
        let script = script.clone();
        let cursors = Arc::clone(&cursors);
        let server = Arc::clone(&pair.server);
        _server_guard = pair.server.on_message(Arc::new(move |message| {
            let value = message.to_value();
            recorder
                .messages
                .lock()
                .expect("messages")
                .push(value.clone());
            recorder
                .lines
                .lock()
                .expect("lines")
                .push(message.to_line());
            if value.get("id").is_none() || value.get("method").is_none() {
                return;
            }
            let Some(method) = value["method"].as_str() else {
                return;
            };
            let Some(answers) = script.get(method) else {
                return;
            };
            let index = {
                let mut cursors = cursors.lock().expect("cursors");
                let index = *cursors.get(method).unwrap_or(&0);
                cursors.insert(method.to_string(), index + 1);
                index
            };
            let answer = answers[index.min(answers.len() - 1)].clone();
            let server = Arc::clone(&server);
            let sender = sender.clone();
            tokio::spawn(async move {
                let _ = sender.send(Value::Null);
                for (emission_method, params) in &answer.emit {
                    let mut notification = Map::new();
                    notification.insert("jsonrpc".into(), "2.0".into());
                    notification.insert("method".into(), emission_method.clone().into());
                    if let Some(params) = params {
                        notification.insert("params".into(), params.clone());
                    }
                    let _ = server
                        .send(
                            dpi_mcp::protocol::jsonrpc::parse_json_rpc_message(Value::Object(
                                notification,
                            ))
                            .expect("notification"),
                            McpTransportSendOptions::default(),
                        )
                        .await;
                }
                if answer.pending {
                    return;
                }
                let mut response = Map::new();
                response.insert("jsonrpc".into(), "2.0".into());
                response.insert("id".into(), value["id"].clone());
                match answer.error {
                    Some((code, message, data)) => {
                        let mut error = Map::new();
                        error.insert("code".into(), code.into());
                        error.insert("message".into(), message.into());
                        if let Some(data) = data {
                            error.insert("data".into(), data);
                        }
                        response.insert("error".into(), Value::Object(error));
                    }
                    None => {
                        let result = match answer.result {
                            Some(Value::String(name)) if name == "@echo-params" => {
                                value.get("params").cloned().unwrap_or(Value::Null)
                            }
                            Some(result) => result,
                            None => Value::Object(Map::new()),
                        };
                        response.insert("result".into(), result);
                    }
                }
                let _ = server
                    .send(
                        dpi_mcp::protocol::jsonrpc::parse_json_rpc_message(Value::Object(response))
                            .expect("response"),
                        McpTransportSendOptions::default(),
                    )
                    .await;
            });
        }));
    }
    pair.server.start().await.expect("server start");
    // Answers are queued in order; draining the queue is what keeps the ordering, not the task ids.
    let drainer = {
        let cursors = Arc::clone(&cursors);
        tokio::spawn(async move {
            while receiver.recv().await.is_some() {
                let _ = &cursors;
            }
        })
    };

    // The client, from the case's own options.
    let mut options = McpClientOptions::new("oracle-client", "1.0.0");
    let option_object = case["options"].as_object().cloned().unwrap_or_default();
    if let Some(title) = option_object.get("title").and_then(Value::as_str) {
        options.title = Some(title.to_string());
    }
    if let Some(timeout) = option_object
        .get("requestTimeoutMs")
        .and_then(Value::as_f64)
    {
        options.request_timeout_ms = Some(timeout);
    }
    if let Some(capabilities) = option_object.get("capabilities") {
        options.capabilities = ClientCapabilities::from_value(capabilities.clone());
    }
    if let Some(roots) = option_object.get("roots").and_then(Value::as_array) {
        let list: Vec<Root> = roots
            .iter()
            .map(|root| Root {
                uri: root["uri"].as_str().expect("uri").to_string(),
                name: root.get("name").and_then(Value::as_str).map(str::to_string),
            })
            .collect();
        options.roots = Some(Arc::new(move || Ok(list.clone())));
    }
    let client = McpClient::new(options);

    for method in listened {
        let recorder = Arc::clone(&recorder);
        let method_owned = method.clone();
        let listener: NotificationListener = Arc::new(move |params: Option<&Json>| {
            let recorded = params
                .map(Json::to_string)
                .unwrap_or_else(|| "null".to_string());
            recorder
                .notifications
                .lock()
                .expect("notifications")
                .entry(method_owned.clone())
                .or_default()
                .push(recorded);
        });
        // The guard is dropped at the end of the case, which is what the original's listener list
        // is too: live for as long as the client.
        std::mem::forget(client.on_notification(method, listener));
    }
    {
        let recorder = Arc::clone(&recorder);
        std::mem::forget(client.on_error(Arc::new(move |error: &McpError| {
            recorder
                .errors
                .lock()
                .expect("errors")
                .push(error_value(error));
        })));
    }
    let close_count = Arc::new(AtomicU32::new(0));
    {
        let close_count = Arc::clone(&close_count);
        std::mem::forget(client.on_close(Arc::new(move || {
            close_count.fetch_add(1, Ordering::SeqCst);
        })));
    }
    for handler in case["handlers"].as_array().into_iter().flatten() {
        let method = handler["method"].as_str().expect("method").to_string();
        let scripted = Arc::new(ScriptedHandler {
            method: method.clone(),
            result: handler.get("result").cloned(),
            error: handler
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string),
            aborted: handler
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            recorder: Arc::clone(&recorder),
        });
        std::mem::forget(client.set_request_handler(&method, scripted));
    }

    let mut outcomes: Vec<Value> = Vec::new();
    let mut observed_close_count: Option<u32> = None;
    for step in case["steps"].as_array().expect("steps") {
        let kind = step["kind"].as_str().expect("kind");
        let outcome: Value = match kind {
            "connect" => match client
                .connect(Arc::clone(&pair.client) as Arc<dyn McpTransport>)
                .await
            {
                Ok(result) => {
                    let mut outcome = Map::new();
                    let mut reported = Map::new();
                    reported.insert(
                        "protocolVersion".into(),
                        result.protocol_version.clone().into(),
                    );
                    reported.insert(
                        "capabilities".into(),
                        Value::Object(result.capabilities.clone()),
                    );
                    reported.insert(
                        "serverInfo".into(),
                        serde_json::to_value(&result.server_info).expect("server info"),
                    );
                    if let Some(instructions) = &result.instructions {
                        reported.insert("instructions".into(), instructions.clone().into());
                    }
                    outcome.insert("step".into(), "connect".into());
                    outcome.insert("result".into(), Value::Object(reported));
                    outcome.insert("state".into(), client.connection_state().as_str().into());
                    outcome.insert(
                        "reportedProtocolVersion".into(),
                        client
                            .protocol_version()
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                    );
                    outcome.insert(
                        "reportedServerInfo".into(),
                        match client.server_info() {
                            Some(info) => serde_json::to_value(&info).expect("server info"),
                            None => Value::Null,
                        },
                    );
                    outcome.insert(
                        "reportedCapabilities".into(),
                        match client.server_capabilities() {
                            Some(capabilities) => Value::Object(capabilities),
                            None => Value::Null,
                        },
                    );
                    outcome.insert(
                        "reportedInstructions".into(),
                        client
                            .instructions()
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                    );
                    Value::Object(outcome)
                }
                Err(error) => {
                    let mut outcome = step_outcome(Err(error));
                    outcome.insert("step".into(), "connect".into());
                    Value::Object(outcome)
                }
            },
            "listTools" => tool_list_outcome(
                kind,
                client
                    .list_tools(&McpRequestOptions::default())
                    .await
                    .map(|tools| Value::Array(tools.iter().map(|tool| tool.to_value()).collect())),
            ),
            "listResources" => tool_list_outcome(
                kind,
                client
                    .list_resources(&McpRequestOptions::default())
                    .await
                    .map(|items| Value::Array(items.iter().map(|item| item.to_value()).collect())),
            ),
            "listResourceTemplates" => tool_list_outcome(
                kind,
                client
                    .list_resource_templates(&McpRequestOptions::default())
                    .await
                    .map(|items| Value::Array(items.iter().map(|item| item.to_value()).collect())),
            ),
            "listResourcesPage" => {
                let cursor = step.get("cursor").and_then(Value::as_str);
                tool_list_outcome(
                    kind,
                    client
                        .list_resources_page(cursor, &McpRequestOptions::default())
                        .await
                        .map(|page| {
                            let mut object = Map::new();
                            object.insert(
                                "resources".into(),
                                Value::Array(
                                    page.resources.iter().map(|item| item.to_value()).collect(),
                                ),
                            );
                            if let Some(cursor) = page.next_cursor {
                                object.insert("nextCursor".into(), cursor.into());
                            }
                            Value::Object(object)
                        }),
                )
            }
            "listResourceTemplatesPage" => {
                let cursor = step.get("cursor").and_then(Value::as_str);
                tool_list_outcome(
                    kind,
                    client
                        .list_resource_templates_page(cursor, &McpRequestOptions::default())
                        .await
                        .map(|page| {
                            let mut object = Map::new();
                            object.insert(
                                "resourceTemplates".into(),
                                Value::Array(
                                    page.resource_templates
                                        .iter()
                                        .map(|item| item.to_value())
                                        .collect(),
                                ),
                            );
                            if let Some(cursor) = page.next_cursor {
                                object.insert("nextCursor".into(), cursor.into());
                            }
                            Value::Object(object)
                        }),
                )
            }
            "readResource" => tool_list_outcome(
                kind,
                client
                    .read_resource(
                        step["uri"].as_str().expect("uri"),
                        &McpRequestOptions::default(),
                    )
                    .await
                    .map(|result| {
                        let mut object = Map::new();
                        object.insert(
                            "contents".into(),
                            Value::Array(
                                result
                                    .contents
                                    .iter()
                                    .map(|contents| contents.to_value())
                                    .collect(),
                            ),
                        );
                        Value::Object(object)
                    }),
            ),
            "callTool" => {
                let arguments = step.get("arguments").and_then(Value::as_object).cloned();
                tool_list_outcome(
                    kind,
                    client
                        .call_tool(
                            step["tool"].as_str().expect("tool"),
                            arguments,
                            &McpRequestOptions::default(),
                        )
                        .await
                        .map(call_tool_value),
                )
            }
            "callToolWithProgress" => {
                let recorder = Arc::clone(&recorder);
                let progress: Arc<
                    dyn Fn(&dpi_mcp::protocol::types::ProgressNotification) + Send + Sync,
                > = Arc::new(move |notification| {
                    recorder
                        .progress
                        .lock()
                        .expect("progress")
                        .push(serde_json::to_value(notification).expect("progress"));
                });
                let options = McpRequestOptions {
                    timeout_ms: step.get("timeoutMs").and_then(Value::as_f64),
                    on_progress: Some(progress),
                    ..McpRequestOptions::default()
                };
                tool_list_outcome(
                    kind,
                    client
                        .call_tool(
                            step["tool"].as_str().expect("tool"),
                            Some(Map::new()),
                            &options,
                        )
                        .await
                        .map(call_tool_value),
                )
            }
            "ping" => tool_list_outcome(
                kind,
                client
                    .ping(&McpRequestOptions::default())
                    .await
                    .map(|()| Value::Null),
            ),
            "notify" => tool_list_outcome(
                kind,
                client
                    .notify(
                        step["method"].as_str().expect("method"),
                        (!step.get("params").map(Value::is_null).unwrap_or(true))
                            .then(|| parse_params(step)),
                    )
                    .await
                    .map(|()| Value::Null),
            ),
            "request" => {
                let options = if step
                    .get("onProgress")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    McpRequestOptions {
                        on_progress: Some(Arc::new(|_| {})),
                        ..McpRequestOptions::default()
                    }
                } else {
                    McpRequestOptions::default()
                };
                tool_list_outcome(
                    kind,
                    client
                        .request(
                            step["method"].as_str().expect("method"),
                            // Absent params must stay absent: the original declares `params?`, so a
                            // request without them omits the key rather than sending null.
                            step.get("params").map(parse_params_value),
                            &options,
                        )
                        .await,
                )
            }
            "abort" => {
                let controller = dpi_mcp::abort::AbortController::new();
                let options = McpRequestOptions {
                    signal: Some(controller.signal()),
                    timeout_ms: step.get("timeoutMs").and_then(Value::as_f64),
                    ..McpRequestOptions::default()
                };
                let request = {
                    let client = client.clone();
                    let method = step["method"].as_str().expect("method").to_string();
                    // `paramsText` keeps the field order the original sent.
                    let params = step.get("params").map(|_| parse_params(step));
                    tokio::spawn(async move { client.request(&method, params, &options).await })
                };
                settle(2).await;
                controller.abort(step.get("reason").and_then(Value::as_str).unwrap_or("stop"));
                let result = request.await.expect("request task");
                tool_list_outcome(kind, result)
            }
            "timeout" => {
                let options = McpRequestOptions {
                    timeout_ms: step.get("timeoutMs").and_then(Value::as_f64),
                    ..McpRequestOptions::default()
                };
                tool_list_outcome(
                    kind,
                    client
                        .request(
                            step["method"].as_str().expect("method"),
                            // Absent params must stay absent: the original declares `params?`, so a
                            // request without them omits the key rather than sending null.
                            step.get("params").map(parse_params_value),
                            &options,
                        )
                        .await,
                )
            }
            "close" => {
                client.close().await.expect("close");
                let mut outcome = Map::new();
                outcome.insert("step".into(), "close".into());
                outcome.insert("state".into(), client.connection_state().as_str().into());
                Value::Object(outcome)
            }
            "observeCloseCount" => {
                let count = close_count.load(Ordering::SeqCst);
                observed_close_count = Some(count);
                json!({ "step": "observeCloseCount", "count": count })
            }
            "serverRequest" => {
                let mut request = Map::new();
                request.insert("jsonrpc".into(), "2.0".into());
                request.insert("id".into(), step["id"].clone());
                request.insert("method".into(), step["method"].clone());
                if let Some(params) = step.get("params") {
                    request.insert("params".into(), params.clone());
                }
                send_server(&pair, Value::Object(request)).await;
                settle(0).await;
                json!({ "step": "serverRequest", "result": Value::Null })
            }
            "serverNotify" => {
                let mut notification = Map::new();
                notification.insert("jsonrpc".into(), "2.0".into());
                notification.insert("method".into(), step["method"].clone());
                if let Some(params) = step.get("params") {
                    notification.insert("params".into(), params.clone());
                }
                send_server(&pair, Value::Object(notification)).await;
                settle(0).await;
                json!({ "step": "serverNotify", "result": Value::Null })
            }
            "serverResponse" => {
                let mut response = Map::new();
                response.insert("jsonrpc".into(), "2.0".into());
                response.insert("id".into(), step["id"].clone());
                response.insert("result".into(), step["result"].clone());
                send_server(&pair, Value::Object(response)).await;
                settle(0).await;
                json!({ "step": "serverResponse", "result": Value::Null })
            }
            "serverClose" => {
                pair.server.close().await.expect("server close");
                settle(0).await;
                json!({ "step": "serverClose", "state": client.connection_state().as_str() })
            }
            other => panic!("unknown step {other}"),
        };
        outcomes.push(outcome);
    }

    settle(0).await;
    let close_count_before =
        observed_close_count.unwrap_or_else(|| close_count.load(Ordering::SeqCst));
    let _ = client.close().await;
    settle(0).await;
    drainer.abort();

    let mut recorded_notifications = Map::new();
    for (method, entries) in recorder.notifications.lock().expect("notifications").iter() {
        // The fixture records these as objects, so compare as values; a listener's params being in
        // the server's order is already covered by the `lines` comparison of the bytes sent.
        recorded_notifications.insert(
            method.clone(),
            Value::Array(
                entries
                    .iter()
                    .map(|entry| {
                        serde_json::from_str(entry).expect("a recorded notification is JSON")
                    })
                    .collect(),
            ),
        );
    }
    json!({
        "outcomes": outcomes,
        "messages": Value::Array(recorder.messages.lock().expect("messages").clone()),
        "lines": Value::Array(
            recorder
                .lines
                .lock()
                .expect("lines")
                .iter()
                .map(|line| Value::String(line.clone()))
                .collect::<Vec<_>>()
        ),
        "notifications": Value::Object(recorded_notifications),
        "errors": Value::Array(recorder.errors.lock().expect("errors").clone()),
        "progress": Value::Array(recorder.progress.lock().expect("progress").clone()),
        "handlerCalls": Value::Array(recorder.handler_calls.lock().expect("handler calls").clone()),
        "closeCount": close_count_before,
        "finalCloseCount": close_count.load(Ordering::SeqCst),
        "finalState": client.connection_state().as_str(),
    })
}

/// A fixture's `params` as ordered JSON, so a replay reproduces the field order the original wrote.
/// A step's params, in the order the original sent them.
///
/// The fixture records `paramsText`, the exact bytes `JSON.stringify` produced, because the field
/// order of a notification is part of what the server reads. Re-serialising `params` instead would
/// sort it - `Value`'s map is a `BTreeMap` here - and turn `{"progressToken":99,"progress":1}` into
/// `{"progress":1,"progressToken":99}`.
fn parse_params(step: &Value) -> dpi_mcp::js_json::Json {
    if let Some(text) = step.get("paramsText").and_then(Value::as_str) {
        return dpi_mcp::js_json::Json::parse(text).expect("paramsText parses");
    }
    parse_params_value(step.get("params").unwrap_or(&Value::Null))
}

/// A bare `Value` as params, for the step kinds that read the field directly.
fn parse_params_value(value: &Value) -> dpi_mcp::js_json::Json {
    dpi_mcp::js_json::Json::parse(&serde_json::to_string(value).expect("params serialize"))
        .expect("params parse")
}

/// A list-shaped step's outcome, with the step's kind recorded.
fn tool_list_outcome(kind: &str, result: Result<Value, McpError>) -> Value {
    let mut outcome = step_outcome(result);
    outcome.insert("step".into(), kind.into());
    Value::Object(outcome)
}

/// A `CallToolResult` as the fixture records it: the blocks, then the fields the server sent.
fn call_tool_value(result: dpi_mcp::protocol::types::CallToolResult) -> Value {
    let mut object = Map::new();
    object.insert(
        "content".into(),
        Value::Array(
            result
                .content
                .iter()
                .map(|block| block.to_value())
                .collect(),
        ),
    );
    if let Some(structured) = result.structured_content {
        object.insert("structuredContent".into(), structured);
    }
    if let Some(is_error) = result.is_error {
        object.insert("isError".into(), is_error.into());
    }
    Value::Object(object)
}

/// Send a message from the scripted server. A closed pair is expected once a case closed it.
async fn send_server(pair: &InMemoryTransportPair, value: Value) {
    let message = dpi_mcp::protocol::jsonrpc::parse_json_rpc_message(value).expect("message");
    let _ = pair
        .server
        .send(message, McpTransportSendOptions::default())
        .await;
}

/// Let queued messages be delivered. The port's in-memory transport delivers on its own task, so a
/// few yields are enough for a round trip; a socket would need a real wait.
async fn settle(rounds: usize) {
    for _ in 0..rounds.max(8) {
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test]
async fn client_matches_the_original() {
    let fixture = fixture();
    let listened: Vec<String> = fixture["meta"]["listenedMethods"]
        .as_array()
        .expect("listened methods")
        .iter()
        .map(|method| method.as_str().expect("method").to_string())
        .collect();
    let cases = fixture["client"].as_array().expect("client cases");
    assert!(!cases.is_empty(), "the fixture has client cases");
    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().expect("name");

        let actual = replay(case, &listened).await;
        for key in [
            "outcomes",
            "messages",
            "lines",
            "notifications",
            "errors",
            "progress",
            "handlerCalls",
            "closeCount",
            "finalCloseCount",
            "finalState",
        ] {
            let expected = &case[key];
            let actual = &actual[key];
            if expected != actual {
                failures.push(format!(
                    "{name}.{key}:\n  expected {}\n  actual   {}",
                    stringify(expected, None),
                    stringify(actual, None)
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} client case(s) differ from the original:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn content_conversion_matches_the_original() {
    let fixture = fixture();
    let cases = fixture["content"].as_array().expect("content cases");
    assert!(!cases.is_empty(), "the fixture has content cases");
    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let blocks = parse_content_blocks(&case["content"]);
        let structured = case.get("structuredContent");
        let actual: Vec<Value> = to_llm_content(&blocks, structured)
            .iter()
            .map(LlmContent::to_value)
            .collect();
        let expected = case["result"].as_array().cloned().unwrap_or_default();
        if Value::Array(actual.clone()) != Value::Array(expected.clone()) {
            failures.push(format!(
                "{name}:\n  expected {}\n  actual   {}",
                stringify(&Value::Array(expected), None),
                stringify(&Value::Array(actual), None)
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} content case(s) differ:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// A saver that records what it was given, like the original's test double.
struct RecordingSaver {
    saved: Mutex<Vec<(String, String)>>,
    fail: bool,
}

#[async_trait::async_trait]
impl McpOutputSaver for RecordingSaver {
    async fn save(&self, data: SavedData<'_>, extension: &str) -> Result<String, McpError> {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(data.as_bytes());
        self.saved
            .lock()
            .expect("saved")
            .push((encoded, extension.to_string()));
        if self.fail {
            return Err(McpError::transport("disk full"));
        }
        Ok(format!("/tmp/saved{extension}"))
    }
}

#[tokio::test]
async fn output_limit_matches_the_original() {
    let fixture = fixture();
    let cases = fixture["outputLimit"]
        .as_array()
        .expect("output limit cases");
    assert!(!cases.is_empty(), "the fixture has output-limit cases");
    let image = LlmContent::image("AAAA", "image/png");
    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let text = case["text"].as_str().expect("text");
        let content = vec![LlmContent::text(text.to_string()), image.clone()];
        let saved_saver = Arc::new(RecordingSaver {
            saved: Mutex::new(Vec::new()),
            fail: false,
        });
        let failed_saver = Arc::new(RecordingSaver {
            saved: Mutex::new(Vec::new()),
            fail: true,
        });
        let mut produced: Vec<(&str, Value)> = Vec::new();
        if !case["saved"].is_null() {
            let limited = limit_mcp_content(&content, Some(saved_saver.as_ref())).await;
            produced.push(("saved", limited_value(limited)));
        }
        if !case["unsaved"].is_null() {
            let limited = limit_mcp_content(&content, None).await;
            produced.push(("unsaved", limited_value(limited)));
        }
        if !case["failed"].is_null() {
            let limited = limit_mcp_content(&content, Some(failed_saver.as_ref())).await;
            produced.push(("failed", limited_value(limited)));
        }
        for (field, actual) in produced {
            let expected = &case[field];
            if &actual != expected {
                failures.push(format!(
                    "{name}.{field}:\n  expected {}\n  actual   {}",
                    stringify(expected, None),
                    stringify(&actual, None)
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} output-limit case(s) differ:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
    assert_eq!(MCP_OUTPUT_MAX_BYTES, 20 * 1024);
}

fn limited_value(limited: dpi_mcp::output_limit::LimitedMcpContent) -> Value {
    json!({
        "content": Value::Array(limited.content.iter().map(LlmContent::to_value).collect()),
        "fullOutputPath": limited.full_output_path.map(Value::String).unwrap_or(Value::Null),
    })
}

#[test]
fn naming_matches_the_original() {
    let fixture = fixture();
    let naming = &fixture["naming"];
    let mut failures = Vec::new();
    for case in naming["toolNameCases"].as_array().expect("tool names") {
        let server = case["server"].as_str().expect("server");
        let tool = case["tool"].as_str().expect("tool");
        let plain = format!("mcp__{server}__{tool}")
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || character == '_' {
                    character
                } else {
                    '_'
                }
            })
            .collect::<String>();
        let actual = json!({
            "name": create_mcp_tool_name(server, tool, |_| false),
            "takenName": create_mcp_tool_name(server, tool, |candidate| candidate == plain),
        });
        let expected = json!({ "name": case["name"], "takenName": case["takenName"] });
        if actual != expected {
            failures.push(format!(
                "{server}/{tool}: expected {expected}, actual {actual}"
            ));
        }
    }
    for case in naming["namespaceCases"].as_array().expect("namespaces") {
        let server = case["server"].as_str().expect("server");
        let actual = mcp_namespace(server);
        if Value::String(actual.clone()) != case["namespace"] {
            failures.push(format!(
                "{server}: expected {}, actual {actual}",
                case["namespace"]
            ));
        }
    }
    for case in naming["summaryCases"].as_array().expect("summaries") {
        let description = case["description"].as_str();
        let instructions = case["instructions"].as_str();
        let actual = mcp_server_summary(description, instructions);
        if Value::String(actual.clone()) != case["summary"] {
            failures.push(format!(
                "{description:?}/{instructions:?}: expected {}, actual {actual}",
                case["summary"]
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} naming case(s) differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn config_validation_matches_the_original() {
    let fixture = fixture();
    let config = &fixture["config"];
    let mut failures = Vec::new();
    let check = |name: &str, raw: &Value, options: &McpServerConfigOptions<'_>| -> Value {
        let result = validate_mcp_server_config(name, raw, options);
        let mut object = Map::new();
        object.insert("kind".into(), result.kind().into());
        match result {
            dpi_mcp::config::McpServerConfigResult::Invalid { error } => {
                object.insert("error".into(), error.into());
            }
            dpi_mcp::config::McpServerConfigResult::Stdio(entry)
            | dpi_mcp::config::McpServerConfigResult::Http(entry) => {
                object.insert("config".into(), Value::Object(entry));
            }
        }
        Value::Object(object)
    };
    for case in config["cases"].as_array().expect("config cases") {
        let name = case["name"].as_str().expect("name");
        let actual = check(name, &case["raw"], &McpServerConfigOptions::default());
        let expected = config_expected(case);
        if actual != expected {
            failures.push(format!(
                "{name}/{}\n  expected {}\n  actual   {}",
                stringify(&case["raw"], None),
                stringify(&expected, None),
                stringify(&actual, None)
            ));
        }
    }
    // The `cimd` path with the application's check, whose callbacks the fixture also records.
    let checked: Mutex<Vec<Option<String>>> = Mutex::new(Vec::new());
    let callback = |url: Option<&str>| {
        checked
            .lock()
            .expect("checked")
            .push(url.map(str::to_string));
        url.filter(|url| url.ends_with("/other"))
            .map(|_| "the documents do not list it".to_string())
    };
    let options = McpServerConfigOptions {
        check_metadata_document_callback: Some(&callback),
    };
    for case in config["withCheck"].as_array().expect("cimd cases") {
        let name = case["name"].as_str().expect("name");
        let actual = check(name, &case["raw"], &options);
        let expected = config_expected(case);
        if actual != expected {
            failures.push(format!(
                "{name} (with check)\n  expected {}\n  actual   {}",
                stringify(&expected, None),
                stringify(&actual, None)
            ));
        }
    }
    let expected_checked: Vec<Value> = config["checked"].as_array().expect("checked").clone();
    let actual_checked: Vec<Value> = checked
        .into_inner()
        .expect("checked")
        .into_iter()
        .map(|entry| entry.map(Value::String).unwrap_or(Value::Null))
        .collect();
    if Value::Array(actual_checked.clone()) != Value::Array(expected_checked.clone()) {
        failures.push(format!(
            "checked callbacks: expected {}, actual {}",
            stringify(&Value::Array(expected_checked), None),
            stringify(&Value::Array(actual_checked), None)
        ));
    }
    for case in config["overrides"].as_array().expect("overrides") {
        let entry = case["entry"].as_object().expect("entry");
        let actual = dpi_mcp::config::is_mcp_server_override(entry);
        if Value::Bool(actual) != case["override"] {
            failures.push(format!(
                "override {}\n  expected {}, actual {actual}",
                stringify(&case["entry"], None),
                case["override"]
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} config case(s) differ:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// A validator case's expected value: its `kind` plus the `error` or the `config`.
fn config_expected(case: &Value) -> Value {
    let mut object = Map::new();
    object.insert("kind".into(), case["kind"].clone());
    if let Some(error) = case.get("error") {
        object.insert("error".into(), error.clone());
    }
    if let Some(config) = case.get("config") {
        object.insert("config".into(), config.clone());
    }
    Value::Object(object)
}

#[tokio::test]
async fn schemas_and_model_content_match_the_original() {
    let fixture = fixture();
    let schemas = &fixture["schemas"];
    let mut failures = Vec::new();

    for case in schemas["inputSchemas"].as_array().expect("input schemas") {
        let actual = Value::Object(normalize_mcp_input_schema_value(&case["schema"]));
        if actual != case["result"] {
            failures.push(format!(
                "normalize {}: expected {}, actual {}",
                stringify(&case["schema"], None),
                stringify(&case["result"], None),
                stringify(&actual, None)
            ));
        }
    }

    for case in schemas["resultSchemas"].as_array().expect("result schemas") {
        let schema = case.get("schema").filter(|value| !value.is_null());
        let actual = Value::Object(create_mcp_result_schema(schema));
        if actual != case["result"] {
            failures.push(format!(
                "result schema {}: expected {}, actual {}",
                stringify(&case["schema"], None),
                stringify(&case["result"], None),
                stringify(&actual, None)
            ));
        }
    }

    for case in schemas["modelContent"].as_array().expect("model content") {
        let name = case["name"].as_str().expect("name");
        let blocks = parse_content_blocks(&case["content"]);
        let options_json = &case["options"];
        let saver = Arc::new(RecordingSaver {
            saved: Mutex::new(Vec::new()),
            fail: options_json
                .get("fail")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
        let read_tool = options_json.get("readTool").and_then(Value::as_str);
        let options = McpModelContentOptions {
            save_output: options_json
                .get("save")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                .then_some(saver.as_ref() as &dyn McpOutputSaver),
            read_resource_tool: read_tool,
        };
        let structured = options_json.get("structuredContent");
        let actual = to_mcp_model_content("docs", &blocks, structured, &options).await;
        let actual: Vec<Value> = actual.iter().map(LlmContent::to_value).collect();
        let expected = case["result"].as_array().cloned().unwrap_or_default();
        if Value::Array(actual.clone()) != Value::Array(expected.clone()) {
            failures.push(format!(
                "{name}: expected {}, actual {}",
                stringify(&Value::Array(expected), None),
                stringify(&Value::Array(actual), None)
            ));
        }
        let saved: Vec<Value> = saver
            .saved
            .lock()
            .expect("saved")
            .iter()
            .map(|(data, extension)| json!({ "data": data, "extension": extension }))
            .collect();
        let expected_saved = case["saved"].as_array().cloned().unwrap_or_default();
        if Value::Array(saved.clone()) != Value::Array(expected_saved.clone()) {
            failures.push(format!(
                "{name}.saved: expected {}, actual {}",
                stringify(&Value::Array(expected_saved), None),
                stringify(&Value::Array(saved), None)
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "{} schema or model-content case(s) differ:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}
