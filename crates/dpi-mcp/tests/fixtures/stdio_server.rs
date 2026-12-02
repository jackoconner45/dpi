// A trivial stdio MCP server, for the integration test and for `tools/verify-oracles.sh`.
//
// It is a test fixture, not part of the library: it reads newline-delimited JSON-RPC on stdin and
// answers `initialize`, `tools/list`, `tools/call` and `ping`. It ignores notifications, as a server
// does, and announces itself on stderr so the transport's stderr handling is observable.
//
// SPOKEN_PROTOCOL_VERSION overrides the protocol version it reports, which is how the client's
// version negotiation is exercised without a second binary.

use std::io::{BufRead, Write};

fn main() {
    // A server announces itself on stderr; a client must keep that separate from stdout's framing.
    eprintln!("dpi-mcp-stdio-fixture ready");
    let version =
        std::env::var("SPOKEN_PROTOCOL_VERSION").unwrap_or_else(|_| "2025-06-18".to_string());
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let Some(id) = value.get("id").cloned() else {
            // A notification: `notifications/initialized` and friends are not answered.
            continue;
        };
        let method = value
            .get("method")
            .and_then(|method| method.as_str())
            .unwrap_or("");
        let response = match method {
            "initialize" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "stdio-fixture", "version": "1.0.0" },
                    "instructions": "Fixture server.\nSecond line.",
                },
            }),
            "tools/list" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": [{ "name": "echo", "inputSchema": { "type": "object" } }] },
            }),
            "tools/call" => {
                let text = value
                    .get("params")
                    .and_then(|params| params.get("arguments"))
                    .and_then(|arguments| arguments.get("text"))
                    .and_then(|text| text.as_str())
                    .unwrap_or("");
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "content": [{ "type": "text", "text": text }] },
                })
            }
            "ping" => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            _ => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "not found" },
            }),
        };
        // One message per line, which is MCP's stdio framing.
        let _ = writeln!(stdout, "{response}");
        let _ = stdout.flush();
    }
}
