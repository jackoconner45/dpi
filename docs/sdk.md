# SDK

dpi has no published npm package. The TypeScript SDK in Pi (`@earendil-works/pi-coding-agent`) is a
Node library, and this build does not ship one: the agent is a Rust workspace whose binary is the
supported product.

There are three ways to embed it, in order of how much of dpi you want to share a process with:

| Surface | Use it when | Language |
| --- | --- | --- |
| [RPC mode](rpc.md) | a program drives a session: prompts, model changes, tools, extension dialogs | any, over stdin/stdout |
| [JSON event stream](json.md) | one run, consumed as structured events | any, over stdout |
| the `dpi-coding-agent` crate | you are writing Rust and want the session, tools and runtime in-process | Rust |

RPC mode is the equivalent of what Pi's SDK gives a TypeScript program: it starts one long-lived
agent process, answers correlated requests and delivers session events. It is documented in
[RPC](rpc.md), [RPC commands](rpc-commands.md) and [RPC extension UI](rpc-extension-ui.md).

```sh
dpi --mode rpc --offline --no-extensions --no-mcp
```

A client writes one JSON request per line to stdin and reads one JSON response or notification per
line from stdout. [examples/rpc-client.ts](../examples/rpc-client.ts) is a client in TypeScript
against the protocol (it speaks the wire format; it needs no dpi package); it is the shape a port to
another language follows.

```json
{"id":"1","type":"prompt","params":{"message":"What files are in the current directory?"}}
```

## From Rust

The workspace's `dpi-coding-agent` crate is the same code the binary runs. Build a session with
`AgentSessionBuilder` (`core/session_builder.rs`), drive it with `AgentSession::prompt`, and read the
event stream it yields; the crate's own tests under `crates/dpi-coding-agent/tests/` are the worked
examples. The crate documents its public surface in `cargo doc -p dpi-coding-agent`.

## What the TypeScript SDK documents

Pi's SDK reference (session lifecycle, `AgentSession` methods, tool definitions in TypeScript,
provider objects) describes that Node library. None of it is an API this build offers, and the
`examples/sdk/` tree is Pi's TypeScript source kept for reference; see
[examples/README.md](../examples/README.md) for what runs under dpi and what does not.
