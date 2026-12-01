#!/usr/bin/env python3
"""Deterministic OpenAI-compatible mock for the TUI/request parity probes.

Run it with a port, then point an agent `models.json` at `http://127.0.0.1:<port>/v1`:

    python3 tools/parity/mock_openai.py 18080

Behaviour is driven by the last user message:

  * contains "BOOM"                    -> HTTP 402 with a JSON error body.
  * contains "TOOLCALL" and no tool    -> stream a `read` call (a `mock.txt` argument).
    result in the request yet
  * anything else                      -> stream `MOCK_REPLY: <text>` word by word, then a usage chunk.

Every request body is appended to $PARITY_LOG (default /tmp/parity/requests.jsonl) so a probe can
prove which prompt reached the provider, which is how the ported system prompt, tool list and prompt
sections are compared against the original's rather than eyeballed.
"""
import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG = os.environ.get("PARITY_LOG", "/tmp/parity/requests.jsonl")


def chunk(delta, finish=None):
    return {
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 1700000000,
        "model": "mock-echo-1",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    }


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):  # keep probe output clean
        pass

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        raw = self.rfile.read(length)
        body = json.loads(raw or b"{}")
        with open(LOG, "a") as handle:
            handle.write(json.dumps(body) + "\n")

        messages = body.get("messages", [])
        last_user = ""
        for message in messages:
            if message.get("role") == "user":
                if isinstance(message.get("content"), str):
                    last_user = message["content"]
                else:
                    for part in message.get("content") or []:
                        if part.get("type") == "text":
                            last_user = part.get("text", "")
        has_tool_result = any(m.get("role") == "tool" for m in messages)

        if "BOOM" in last_user:
            payload = json.dumps(
                {"error": {"message": "mock upstream refused the request", "type": "invalid_request_error", "code": 402}}
            ).encode()
            self.send_response(402)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return

        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.send_header("connection", "keep-alive")
        self.end_headers()

        def send(obj):
            self.wfile.write(b"data: " + json.dumps(obj).encode() + b"\n\n")
            self.wfile.flush()

        send(chunk({"role": "assistant", "content": ""}))
        if "TOOLCALL" in last_user and not has_tool_result:
            send(chunk({"tool_calls": [
                {"index": 0, "id": "call_mock_read", "type": "function",
                 "function": {"name": "read", "arguments": ""}}
            ]}))
            send(chunk({"tool_calls": [
                {"index": 0, "function": {"arguments": json.dumps({"path": "mock.txt"})}}
            ]}))
            send(chunk({}, finish="tool_calls"))
        else:
            text = "MOCK_REPLY: " + last_user.replace("\n", " ")[:80]
            words = text.split(" ")
            slow = "SLOW" in last_user
            for index, word in enumerate(words):
                send(chunk({"content": word + " "}))
                if slow and index < len(words) - 1:
                    time.sleep(0.35)
            send(chunk({}, finish="stop"))
            send({"id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": "mock-echo-1",
                  "choices": [], "usage": {"prompt_tokens": 12, "completion_tokens": 7, "total_tokens": 19}})
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()
        # Close the connection so clients that read until EOF also finish.
        self.close_connection = True

    def do_GET(self):
        if self.path.rstrip("/").endswith("/models"):
            payload = json.dumps(
                {"data": [{"id": "mock-echo-1", "object": "model", "created": 1700000000, "owned_by": "mock"}]}
            ).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        self.send_response(404)
        self.send_header("content-length", "0")
        self.end_headers()


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 18080
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
