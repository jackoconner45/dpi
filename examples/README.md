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
| `extensions/gondolin/` | **does not load** | needs `@earendil-works/gondolin` from `node_modules` and a native VM |
| `extensions/custom-provider-anthropic/`, `custom-provider-gitlab-duo/` | **does not load** | import npm packages (`@anthropic-ai/sdk`, …) that are not served |
| `extensions/with-deps/` | **does not load** | demonstrates `node_modules` resolution, which this build does not do |
| extensions importing `ms`, `fs`, `os`, `child_process` without the `node:` prefix | **does not load** | bare Node builtins do not resolve; `node:fs` etc. do |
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
2. Prefix Node builtins with `node:`.
3. Replace npm dependencies with something the host serves (`yaml`, `typebox`, `typescript`), or drop
   them.
4. Replace `ctx.ui.custom` with the text dialogs (`select`, `confirm`, `input`, `editor`) or a
   `registerMessageRenderer`.

The rest of the API — events, tools, commands, renderers, state, providers — is what the documents
under [docs/](../docs/) describe.
