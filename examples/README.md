# Examples

These are Pi's examples, kept because they are the reference for the API dpi implements. Their import
specifiers have been rewritten to `@dpi/*`, which is the namespace this build serves. What runs is
decided by the extension runtime, not by the example: [Extensions](../docs/extensions.md#the-runtime-this-build-provides)
is the authoritative table.

## What runs

| Path | Status | Why |
| --- | --- | --- |
| `extensions/*.ts` that import only `@dpi/*` and `node:` builtins | **runs** | the loader erases the types, links `@dpi/*` from the host and answers `node:` builtins |
| `extensions/doom-overlay/`, `extensions/snake.ts` | **loads, but the screen does not mount** | they draw through `ctx.ui.custom`, which this build answers as cancelled |
| `extensions/gondolin/` | **does not load** | its package drives QEMU through a native `.node` addon, which the QuickJS loader cannot load |
| `extensions/custom-provider-anthropic/`, `custom-provider-gitlab-duo/` | **does not load** | import npm packages (`@anthropic-ai/sdk`, …) that are not served |
| `extensions/with-deps/` | **runs** | its `node_modules` dependency is resolved by the loader, which walks `node_modules` the way Node does |
| extensions importing `fs`, `os`, `child_process` without the `node:` prefix | **runs** | the bare and `node:` spellings are one module, except `test`, `test/reporters`, `sea`, `sqlite` and `quic` |
| `sdk/` | **does not run** | it is Pi's TypeScript SDK (`createAgentSession`); dpi has no npm package. See [SDK](../docs/sdk.md) |
| `rpc-client.ts`, `rpc-extension-ui.ts` | **reference** | they speak the RPC/JSON wire protocol correctly but import `RpcClient` from `@dpi/coding-agent`, which is not published. Use them as the shape of a client for [RPC mode](../docs/rpc.md) |

Run one directly:

```sh
dpi -e examples/extensions/confirm-destructive.ts
```

## Porting an extension

1. Change every `@earendil-works/pi-*` import to its `@dpi/*` name (`@dpi/ai`, `@dpi/ai/compat`,
   `@dpi/ai/models`, `@dpi/ai/oauth`, `@dpi/ai/providers/all`, `@dpi/agent-core`,
   `@dpi/coding-agent`, `@dpi/tui`).
2. Node builtins work in both spellings (`fs` and `node:fs`); only `test`, `test/reporters`, `sea`,
   `sqlite` and `quic` need the `node:` prefix.
3. Leave npm dependencies alone: they resolve from `node_modules`, which the loader walks, or switch
   to something the host serves (`yaml`, `typebox`, `typescript`).
4. Replace `ctx.ui.custom` with the text dialogs (`select`, `confirm`, `input`, `editor`) or a
   `registerMessageRenderer`.

The rest of the API — events, tools, commands, renderers, state, providers — is what the documents
under [docs/](../docs/) describe.
