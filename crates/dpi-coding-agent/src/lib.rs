// The callback types at the extension, MCP and dialog boundaries are genuinely nested closures
// (`Arc<dyn Fn(&str, &str) -> String + Send + Sync>`); naming each one as a `type` would hide the
// signature at the point it is read, and the original has no such alias to mirror.
#![allow(clippy::type_complexity)]

//! Pi's coding agent, ported from `@earendil-works/pi-coding-agent`.
//!
//! The original is 79,258 lines across 266 modules. This crate carries the part that can be ported
//! against what the workspace already has, and states plainly what it left alone.
//!
//! ## What this crate is
//!
//! A coding agent is three things: a tool set that reads and edits a working tree, a session that
//! persists transcripts and configuration, and a model runtime that turns a transcript into requests.
//! All three are here, and so are the modes that drive them: `modes/interactive` renders a session
//! through `dpi-tui`, `modes/print_host` and `modes/rpc/host` are the two machine-facing hosts, and a
//! request goes through `dpi-ai`'s `models_facade::stream`.
//!
//! ## What is deliberately not here
//!
//! [`EXCLUDED`] names the original modules this crate does not carry - 24 of them - each with a reason
//! that `tests/excluded.rs` re-derives from the import graph rather than trusting: 12 reach `dpi-tui`
//! (the original's own entry points and barrel modules, and three of its interactive components), 9 are
//! a JavaScript-runtime boundary (`jiti`, Bun), 2 wrap a native module (`quickjs-wasm`,
//! `highlight.js`), and 1 needs a `dpi-ai` type this workspace does not carry (`ModelsRefreshResult`,
//! for the interactive mode's catalog refresh).
//!
//! A module that imports an excluded module is excluded too, and so is one whose only obstacle is a
//! dependency this workspace cannot host. That closure is what keeps this crate buildable on its own.
//! Every behaviour the port states it does not reproduce is gathered, generated, in `docs/GAPS.md`.
//!
//! ## The remaining gap
//!
//! What is left is no longer absent modules but behaviour inside ported ones: the four built-in
//! extensions are never loaded, and compaction and branch summarization have no model call. The
//! reasons themselves stay at the point they matter: `ModelRegistry`'s stream, classifier and image
//! methods are dpi-ai's facade over the runtime, so a call an extension makes now answers from the same
//! assembly a turn uses.
//!
//! ## Conventions
//!
//! The workspace's, plus two of this package's own that the port keeps:
//!
//!   * **One concept per file, named after the original's**, so a diff against the TypeScript is a
//!     file rename rather than a search.
//!   * **A `Signal` is a [`CancelToken`].** The original threads a DOM `AbortSignal` through almost
//!     every function. The workspace already models that as `dpi_ai_core::CancelToken`, so this crate
//!     takes one instead of defining a third.
//!
//! ## Known deviations
//!
//! Each is stated where it occurs; they are collected in `docs/PACKAGES.md`.

#![deny(unsafe_code)]

pub mod diagnostics;
pub mod event_bus;
pub mod messages;
pub mod migration;
pub mod output_guard;
pub mod timings;

pub mod config;
pub mod bun {
    pub mod restore_sandbox_env;
}

pub mod cli {
    pub mod args;
    pub mod auth_check;
    pub mod auth_command;
    pub mod auth_login;
    pub mod auth_logout;
    pub mod auth_terminal;
    pub mod config_command;
    pub mod config_selector;
    pub mod credential_print;
    pub mod entry;
    pub mod export_assets;
    pub mod file_processor;
    pub mod initial_message;
    pub mod list_models;
    pub mod mcp_command;
    pub mod project_trust;
    pub mod session_builder;
    pub mod session_picker;
    pub mod setup;
    pub mod startup_ui;
    pub mod stdin_login_terminal;
}

pub mod core;
pub mod defaults;
pub mod dpi_ai_schemas;
pub mod dpi_manifest;
pub mod experimental;
pub mod model_config;
pub mod modes;
pub mod preferred_providers;
pub mod provider_matching;
pub mod resolve_config_value;
pub mod settings_defaults;
pub mod settings_manager;
pub mod settings_schema;
pub mod typebox;
pub mod utils;

pub mod mcp_servers;
pub mod migrations;
pub mod package_manager_cli;
pub mod radius;
pub mod radius_mcp;
pub mod session_cwd;
pub mod session_manager;
pub mod trust_manager;

pub mod abort;
pub mod ansi;
pub mod child_process;
pub mod file_mutation_queue;
pub mod json;
pub mod mime;
pub mod output_accumulator;
pub mod output_files;
pub mod path_utils;
pub mod shell;
pub mod sleep;
pub mod text;
pub mod truncate;

pub mod extensions;

/// The original modules this crate does not port, and why. Checked by `tests/excluded.rs`.
///
/// A module is listed here for exactly one of three reasons, in the order they are decided:
/// it needs the TUI, it needs codemode, or it needs a `dpi-ai` piece that is not ported.
pub const EXCLUDED: &[(&str, Reason)] = &[
    // Tui (157 modules)
    ("cli", Reason::Tui),
    ("core/index", Reason::Tui),
    ("extensions/index", Reason::Tui),
    ("index", Reason::Tui),
    ("main", Reason::Tui),
    ("modes/index", Reason::Tui),
    ("modes/interactive/components/dynamic-border", Reason::Tui),
    ("modes/interactive/components/index", Reason::Tui),
    ("modes/interactive/components/themed-text", Reason::Tui),
    ("modes/interactive/interactive-mode", Reason::Tui),
    ("rpc-entry", Reason::Tui),
    // Codemode (0 modules)
    // JsRuntime (10 modules): a JavaScript runtime's boundary, with no Rust counterpart
    ("bun/cli", Reason::JsRuntime),
    ("bun/runtime-setup", Reason::JsRuntime),
    ("bun/sandbox-env-setup", Reason::JsRuntime),
    ("core/extensions/jiti-loader", Reason::JsRuntime),
    ("core/extensions/jiti-static-loader", Reason::JsRuntime),
    ("extensions/codemode/execute.lazy", Reason::JsRuntime),
    ("extensions/codemode/worker", Reason::JsRuntime),
    ("extensions/mcp/cli.lazy", Reason::JsRuntime),
    ("extensions/mcp/runtime.lazy", Reason::JsRuntime),
    // NativeModule (8 modules): an npm package with no Rust counterpart
    ("bun/quickjs-wasm.d", Reason::NativeModule),
    ("utils/highlight-js.d", Reason::NativeModule),
    // AiDispatch (12 modules)
];

/// The original modules this crate intends to port: the slice plan, as opposed to [`EXCLUDED`].
///
/// These are the modules that survive both closures (`dpi-tui`, `dpi-codemode`) and the missing
/// `dpi-ai` dispatch layer. They are listed here so that "not ported yet" is a plan rather than an
/// omission, and `tests/excluded.rs` requires every module to be in exactly one of this list,
/// [`EXCLUDED`], or ported. A slice removes the modules it ports from here.
pub const PENDING: &[&str] = &[];

/// Rust modules whose concept comes from a dependency rather than from the original's own tree.
///
/// `tests/excluded.rs` maps every Rust module to an original module by path, which is what keeps
/// "not ported" from being a silent gap. A few modules are ports of something the original imports
/// from npm instead, and have no counterpart there to map to; each is listed here with the package and
/// the reason, so the exemption is as auditable as an [`EXCLUDED`] entry.
pub const DEPENDENCY_PORTS: &[(&str, &str)] = &[
    (
        "utils/npm_semver",
        "npm `semver` 7.x: `core/package-manager.ts` imports `valid`, `validRange`, `gt`, `satisfies`, \
         `maxSatisfying` and `rcompare`. Rust's `semver` crate speaks a different dialect (no `^`/`~`, no \
         `x` wildcards, no `||` unions, no hyphen ranges, and no `-0` upper bounds), so the npm rules are \
         ported and recorded against the real package in `tests/coding_agent_semver.rs`.",
    ),
    (
        "typebox",
        "npm `typebox` at 1.3.27: `core/settings-schema.ts` and `core/model-config.ts` build their \
schemas with `Type.*` and check documents with `Compile(...).Check`/`.Errors()`. Only the builders \
and keywords those two files use are ported, which is why the module is much smaller than the \
package.",
    ),
    (
        "utils/yaml",
        "npm `yaml` at 2.9.0: `utils/frontmatter.ts` parses its block with the package's `parse`. The \
port is the subset a frontmatter block uses (block mappings and sequences, both block scalar styles, \
one-line flow collections, quoted and plain scalars, comments) and refuses anchors, tags and document \
markers instead of guessing. Named after its consumer's location because the original has no \
`utils/yaml.ts`: it is a dependency, not a module of the package.",
    ),
    (
        "utils/highlight_assets",
        "npm `highlight.js` at 10.7.3: the vendored `lib/core.js` and `lib/languages/*.js` (191 \
grammars), embedded with `include_str!` and generated by `tools/gen-highlight-assets.mjs`. The \
original imports the same files through `utils/syntax-highlight.ts`; there is no original module \
named `highlight-assets.ts`, so this is a dependency port rather than a module of the package.",
    ),
    (
        "utils/highlight_engine",
        "npm `highlight.js` at 10.7.3, executed: the grammars are regex state machines, so the port \
runs the library itself in the workspace's QuickJS (`rquickjs`) instead of reimplementing 191 \
grammars. `utils/syntax-highlight.ts` is the original's counterpart and is ported separately \
(`utils/syntax_highlight.rs` holds its HTML scanner and theme mapping); this module is the engine \
behind `highlight()`/`supportsLanguage()`/`getHighlightLanguageCount()`, which have no Rust \
equivalent in the original's own tree.",
    ),
];

/// Modules of the contract that are deliberately not one-to-one with an original module.
///
/// The extension contract is the clearest case: `core/extensions/types.ts` is one original module and
/// the port splits it by concept (`event`, `reply`, `mod`), because a 2,366-line file of 193 exports
/// is not one concept. Naming them here keeps `tests/excluded.rs` honest, which otherwise requires
/// every Rust module to map to exactly one original one.
pub const CONTRACT_MODULES: &[(&str, &str)] = &[
    (
        "core/extensions/session_access",
        "`core/extensions/loader.ts`: the `ctx.sessionManager` getters and the action members an\n\
extension calls (`appendEntry`, `sendMessage`, `setLabel`, the session name). The original closes\n\
those over the live `AgentSession` inside one JavaScript realm; a QuickJS context per extension\n\
cannot, so the session is handed over as a capability. Split out because that boundary is one\n\
concept and it is what the two bind calls in each host are for.",
    ),
    (
        "core/extensions/model_access",
        "`core/model-registry.ts`: `ctx.modelRegistry`'s `hasConfiguredAuth` and `complete`. The\n\
original's extension API reads the session's own registry directly; here the registry and the\n\
transport are handed over as a capability, because an extension's handler runs on its own thread\n\
and cannot borrow the session. Same information, explicit boundary.",
    ),
    (
        "extensions/js/completions",
        "`core/extensions/types.ts`: a command's `getArgumentCompletions`. The original hands the \n\
function straight to the palette row it builds, because the command and the editor live in one realm; \n\
here the function is a VM value, so the row's synchronous callback posts to the extension's thread and \n\
this table is the bridge. Keyed by (owner, name) because the same command name can be registered twice.",
    ),
    (
        "extensions/js/tool_bridge",
        "`core/tools/*.ts`: `createReadTool`/`createWriteTool`/`createEditTool`/`createBashTool`. The \n\
original builds each tool from a closure over its operations; this crate already has the bodies, so an \n\
extension that asks for one gets the host's tool through `__host.toolDefinition`/`__host.toolCall` \n\
instead of a second JavaScript implementation. The options that cannot cross (a remote `operations`) \n\
are named in the module header.",
    ),
    (
        "modes/interactive/components/extension_footer",
        "`interactive-mode.ts`: the custom footer (`ctx.ui.setFooter`). The original keeps it as a field \
of the mode and swaps the child inside `footerContainer`; here the built-in `SessionFooter` stays \
mounted and this slot draws the extension's component instead of it. Same behaviour, one file, \
because a component the renderer mounts needs a Rust type of its own.",
    ),
    (
        "modes/interactive/components/extension_header",
        "`interactive-mode.ts`: the custom header (`ctx.ui.setHeader`). The original replaces the child \
inside `headerContainer`, keeping the container's blank rows; this slot reproduces that swap over the \
startup header's children.",
    ),
    (
        "modes/interactive/components/extension_editor_slot",
        "`interactive-mode.ts`: the custom editor (`ctx.ui.setEditorComponent`), as the *input* side of\n\
the same swap `extension_footer`/`extension_header` make for drawing. The original replaces the\n\
editor object itself, so its component owns keystrokes and history in one realm; here the built-in\n\
`CustomEditor` stays mounted and this slot forwards input into the extension's VM (`__runInput`),\n\
keeping the built-in text in step with what the component reports. Split out for the same reason as\n\
the footer slot: a component the renderer mounts needs a Rust type of its own.",
    ),
    (
        "extensions/js/provider_bridge",
        "`core/provider-composer.ts`: the JavaScript half of provider composition. The original calls a\n\
registered provider's `stream`/`streamSimple`/`oauth`/`images`/`classifiers`/`refreshModels` as\n\
ordinary functions in its own realm; this module is the handle the Rust composer calls them through.",
    ),
    (
        "modes/interactive/extension_ui",
        "`interactive-mode.ts` and `core/extensions/loader.ts`: the eight pieces of interface state an\n\
extension sets through `ctx.ui` (statuses, widgets, a custom footer/header/editor, the working\n\
indicator, the title). The original keeps them in fields of the interactive mode; the port keeps\n\
them in the JavaScript bridge's `ui_set` table and reads them here, so a frame can repaint after a\n\
dispatch. Same state, a single read side instead of eight fields.",
    ),
    (
        "extensions/js/extension_render_tree",
        "the component tree an extension's renderer answers, rebuilt as `dpi_tui` components. The\n\
original's renderer returns a live component object inside the same JavaScript realm; here it\n\
answers the tree's shape as JSON and this module turns it back into the components the transcript\n\
draws, so a row re-renders at the transcript's width.",
    ),
    (
        "modes/interactive/components/mcp_manager",
        "`extensions/mcp/ui.ts`: the `/mcp` manager view, which the original ships beside its MCP extension and mounts through a registered command. The port draws the same menu from native components, because the manager reads the live host on every paint and a component tree is the shape the port's renderer already has; the menu builders it asks for are in `extensions/mcp/index`.",
    ),
    (
        "extensions/js/fetch_bridge",
        "the `fetch` global Node and Bun give an extension: not a module of the original's tree at\n\
all. QuickJS has no networking, so an extension that calls `fetch` would fail with `fetch is not\n\
defined`; this is the one blocking host call that answers it, over the same `dpi-ai` HTTP client a\n\
provider uses.",
    ),
    (
        "core/agent_session/abort_stream",
        "the `AbortSignal` the original threads through a request's options (`abort-stream.ts` has no\n\
module of its own; the signal is a platform object). The port's `StreamFn` carries no signal, so the\n\
session wraps its transport here and cancels the token per request. Same observable behaviour - a\n\
stopped chunk loop and an aborted message - without widening every provider's signature.",
    ),
    (
        "extensions/js/ai_stream",
        "`@dpi/ai`'s `stream`/`streamSimple`/`complete`/`completeSimple`, as an extension\n\
sees them: api dispatch the package performs in its own realm. Here the extension's call crosses to\n\
the host, which already holds every wire implementation, instead of starting a second SSE stack in\n\
JavaScript. The entry points are the package's, not a module of `coding-agent`.",
    ),
    (
        "modes/interactive/startup_notices",
        "`interactive-mode.ts`: the changelog block, the \"Update Available\" box and the \"Package Updates\n\
Available\" box. The original spreads them over `getChangelogForDisplay`/`showStartupNoticesIfNeeded`,\n\
`showNewVersionNotification` and `showPackageUpdateNotification` inside one 4,000-line mode; they\n\
share one shape (border, coloured text, border), so they are one module here.",
    ),
    (
        "extensions/mcp/binding",
        "`extensions/mcp/index.ts`: the `dpi` the MCP extension reaches. The original's extension module \
imports the session's own API and calls it directly; here the extension was ported against a \
`McpSession` seam, and this is the one adapter that joins the seam to a live session. Same \
information, explicit boundary - and the single place a server's `registerTool` reaches the registry.",
    ),
    (
        "extensions",
        "`core/extensions/types.ts`: the contract's module root, which documents the whole. The original \
module is the union, the handler type and `ExtensionContext` in one file.",
    ),
    (
        "extensions/event",
        "`core/extensions/types.ts`: the `ExtensionEvent` union of 32 members, ported as a tagged enum \
of 39 events. Split out because the union is one concept and 860 lines of the original.",
    ),
    (
        "extensions/tool_definition",
        "`core/extensions/types.ts`: `ToolDefinition` and the tool types around it. Split out because a \
tool's declaration is a concept of its own: the model-facing `AgentTool` is derived from it.",
    ),
    (
        "core",
        "`core/`: the module root for the agent's own modules. The original has no `core.ts`; this is the directory, declared because a module tree needs a root.",
    ),
    (
        "modes",
        "`modes/`: the module root for the render modes. The original has no `modes.ts`; this is the directory.",
    ),
    (
        "bun",
        "`bun/`: the module root for the Bun entry points. The original has no `bun.ts`; this is the directory.",
    ),
    (
        "core/tools",
        "`core/tools/`: the module root for tool helpers. The original has no `core/tools.ts`; this is the directory.",
    ),
    (
        "modes/interactive",
        "`modes/interactive/`: the module root for the interactive mode. The original has no `modes/interactive.ts`; this is the directory.",
    ),
    (
        "core/tools/renderers",
        "`core/tools/renderers.ts`: the per-tool renderer table. A directory root in the port because the table is written one renderer per file.",
    ),
    (
        "session_manager",
        "`core/session-manager.ts`: the session store's module root. The original is one 2,040-line file; the port splits the pure context builders into `context` and the file-backed store into `store`, because the first is testable without a filesystem and the second is not.",
    ),
    (
        "session_manager/context",
        "`core/session-manager.ts`: the context builders, which are pure functions over entries. Split out so they can be tested without a store.",
    ),
    (
        "session_manager/store",
        "`core/session-manager.ts`: the append-only JSONL store, its lock and its boundary walking.",
    ),
    (
        "utils",
        "`utils/`: the module root for the leaf helpers. The original has no `utils.ts`; this is the directory.",
    ),
    (
        "extensions/markdown",
        "`core/extensions/types.ts`: `MarkdownMessageType`, `MarkdownTransformContext`, \
`MarkdownTransformer` and the registration types. Split out because a transformer is a separate extension \
surface from an event handler: it rewrites text before parsing rather than answering an event.",
    ),
    (
        "extensions/reply",
        "`core/extensions/types.ts`: `ExtensionHandler`, the per-event `R` result types, and \
`ExtensionContext`. Split out because a reply is a concept of its own and every event has one.",
    ),
    (
        "extensions/js",
        "`core/extensions/index.ts`: the module root of the JavaScript extension engine. The original's \
`index.ts` re-exports the loader and runner, whose only Rust counterpart is the engine below - the \
loader reads `.ts` through jiti, which has no Rust counterpart, so discovery is in `js/registry`.",
    ),
    (
        "extensions/js/engine",
        "`core/extensions/loader.ts` and `core/extensions/jiti-loader.ts`: loading a JavaScript \
extension and driving its handlers. The original compiles the file with jiti at runtime; the port \
evaluates it in a QuickJS VM it owns, which is the same operation reached differently.",
    ),
    (
        "extensions/js/api",
        "`core/extensions/loader.ts`'s `createExtensionAPI`: the `ExtensionAPI` object, its members, and \
the registrations they produce. The original builds one object of closures over mutable maps; the \
port builds it in `js/prelude.js` and crosses to Rust only for what Rust must do.",
    ),
    (
        "modes/interactive/components",
        "`modes/interactive/components/index.ts`: the components module root. The original re-exports \
46 files from a barrel; the port groups the stateless ones (`leaves.rs`) and gives each stateful \
component its own file, so the root maps to the barrel rather than to one component.",
    ),
    (
        "modes/interactive/components/leaves",
        "`modes/interactive/components/themed-text.ts` and `dynamic-border.ts`: the two components whose \
whole behaviour is a `render` over `dpi-tui`. Grouped because a file per five-line renderer would be \
structure for its own sake.",
    ),
    (
        "core/compaction/estimate",
        "`core/compaction/compaction.ts`, the pure half: `estimateTokens` and its character arithmetic. \
The rest of that file calls a model and stays excluded, so the module it maps to is only partly here.",
    ),
    (
        "bin/dpi-tui-agent",
        "`main.ts` / `cli.ts`: the process entrypoint. The original's `main.ts` (1,088 lines) parses \
arguments, picks a mode and starts it; this binary starts the interactive mode only, because it is \
the one mode whose renderer is ported. A binary is not a module of the package, so it has no path to \
map to.",
    ),
    (
        "extensions/js/registry",
        "`core/extensions/runner.ts`: dispatch, per-extension error isolation, and the last-reply rule, \
plus `discoverExtensionsInDir`/`resolveExtensionEntries` from `loader.ts`. One module because the \
Rust side has no UI context to separate the runner from its discovery.",
    ),
    (
        "core/extensions/runtime_binding",
        "`core/extensions/runner.ts` and `core/extensions/loader.ts`: the adapter that binds a live \
session's `ExtensionRuntime` to the runner and discovers user extensions. The original does both \
inside `ExtensionRunner` and `bindCore`; the port separates the binding so the runner can be tested \
without a session.",
    ),
    (
        "core/agent_session",
        "`core/agent-session.ts` (4,579 lines): the module root, which documents the whole and holds the \
error type. The original is one class; the port splits it by concept, which is why the module is many \
files rather than one.",
    ),
    (
        "core/agent_session/agent_session",
        "`core/agent-session.ts`: the class itself - construction, the read-only surface a mode calls, \
model and thinking selection, the tool registry and disposal.",
    ),
    (
        "core/agent_session/turns",
        "`core/agent-session.ts`: `_startRun`'s loop, `_handlePostAgentRun`, `_checkCompaction`, \
`_prepareRetry` and the two boundary dispatches. The turn loop is one concept and the reason the class \
is hard to read in the original.",
    ),
    (
        "core/agent_session/prompt",
        "`core/agent-session.ts`: `prompt`, `steer`, `followUp`, `sendCustomMessage`, `sendUserMessage`, \
the two queues and `recordBashResult` - prompt intake, and the four gates that decide what happens to \
text that arrives mid-run.",
    ),
    (
        "core/agent_session/start",
        "`core/agent-session.ts`: `_startRun`'s phase change, `_prepareRun`, `_preparePromptAndToolLoadout` \
and `_emitAgentSettled`, split out because preparing a run is where the message order and the phase \
invariant are decided.",
    ),
    (
        "core/agent_session/maintenance",
        "`core/agent-session.ts`: `compact`, `_runAutoCompaction`, `_omitRecoveryAttempt`, \
`_applyBoundaryDrafts`, `_commitBoundaryDrafts` and `_emitSessionCompactFailed`.",
    ),
    (
        "core/agent_session/compaction",
        "`core/agent-session.ts`'s compaction decision (`_checkCompaction`'s three cases) plus \
`core/compaction/compaction.ts`'s `estimateProjectedContextTokens` and `shouldCompact`, which is the \
part of that module that calls no model. The summarization call is a seam.",
    ),
    (
        "core/agent_session/navigation",
        "`core/agent-session.ts`: `navigateTree` and `getUserMessagesForForking`.",
    ),
    (
        "core/agent_session/checkpoints",
        "`core/agent-session.ts`'s `_buildBoundaryContext` and \
`core/compaction/branch-summarization.ts`'s `collectEntriesForBranchSummary`, which is the part of that \
excluded module that walks the tree rather than calling a model.",
    ),
    (
        "core/agent_session/model_selection",
        "`core/agent-session.ts`: `setModel`, `cycleModel`, `setThinkingLevel`, `_getThinkingLevelForModelSwitch`, \
`_recordModelSelection`, `_recordThinkingLevel` and `getNextCycleIndex`.",
    ),
    (
        "core/agent_session/tools",
        "`core/agent-session.ts`: `_refreshToolRegistry`, `_applyToolLoadout`, `_isAllowedTool`, \
`_isActivatable`, `_getToolExposure`, `_getCallableTools`, `_restoreToolsFromTranscript` and the prompt \
snippet normalizers, plus `applyToolModifiers` from `settings-manager.ts`.",
    ),
    (
        "core/agent_session/retry",
        "`core/agent-session.ts`: `_isRetryableError`, `_prepareRetry`'s policy, `retryDelayMs` from \
`dpi-ai`'s `utils/retry.ts` and `_willRetryAfterAgentEnd`.",
    ),
    (
        "core/agent_session/stats",
        "`core/agent-session.ts`: `getSessionStats`, `getContextUsage` and `getLastAssistantText`, plus \
`usage-totals.ts`'s three helpers, which is the whole of that module a session reads.",
    ),
    (
        "core/agent_session/events",
        "`core/agent-session.ts`: `AgentSessionEvent`, the union of the agent's events and the session's own. \
Its own file because a mode's match is written against it.",
    ),
    (
        "core/agent_session/events_handling",
        "`core/agent-session.ts`: `_handleAgentEvent`, `_emitExtensionEvent`, `_dispatchTurnEndBoundary`, \
`_refreshFinalizedContext`, `_findPersistedMessageEntryId`, `_installAgentToolHooks`, \
`_installAgentRequestProjection`, `_installAgentBoundaryHooks`, `_installAgentNextTurnRefresh`, \
`_installHiddenDeclarationsProjection` and `_replaceMessageInPlace` - reducing an agent event into \
persistence, state and dispatch.",
    ),
    (
        "core/agent_session/hooks",
        "`core/agent-session.ts`: the six hook properties it assigns onto the agent \
(`beforeToolCall`, `afterToolCall`, `prepareRequest`, `prepareNextTurn`, `finishTurn`, \
`transformContext`). A type here because an `Agent` takes its hooks at construction.",
    ),
    (
        "core/agent_session/state",
        "`core/agent-session.ts`: the class's forty private fields - the run phase, the queues, the \
compaction and retry handles, and the deferred settle actions.",
    ),
    (
        "core/agent_session/seams",
        "`core/session-manager.ts`, `core/settings-manager.ts`, `core/model-runtime.ts`, \
`core/resource-loader.ts`, `core/cache-warmer.ts` and `core/bash-executor.ts`: the members of each that \
agent-session calls, as traits. Those three modules are being ported in the same batch, so this is the \
explicit join point.",
    ),
    (
        "core/agent_session/extensions",
        "`core/extensions/runner.ts` and `core/extensions/index.ts`: the questions the session asks an \
extension runner, as a trait, plus the no-extension implementation.",
    ),
    (
        "core/agent_session/replies",
        "`core/extensions/runner.ts`: the last-reply rule, which both the tool hooks and the event dispatch \
read. Split out because reading a reply list is one concept.",
    ),
    (
        "core/agent_session/config",
        "`core/agent-session.ts`: `AgentSessionConfig`, `PromptOptions`, `ModelMutationOptions`, \
`ModelCycleResult`, `SessionStats` and `ContextUsage`.",
    ),
    (
        "core/agent_session/skill",
        "`core/agent-session.ts`: `parseSkillBlock` and `_expandSkillCommand`'s format - the grammar of a \
skill block, in both directions.",
    ),
    (
        "cli/entry",
        "`main.ts`: the process entry point's orchestration - subcommands, session resolution, mode \
dispatch and exit codes. The original builds its `InteractiveMode` in the same file; the driver is \
`modes/interactive/tui_renderer`, so this module is the half that runs before a mode starts.",
    ),
    (
        "cli/session_builder",
        "`main.ts`'s `createRuntime` factory and `core/agent-session-services.ts`: the session runtime \
composition every mode drives. Split out because print and RPC need the same runtime the interactive \
mode does, and the original's factory is a closure inside `main`.",
    ),
    (
        "modes/print_host",
        "`modes/print-mode.ts`: the process half - the session, its binding and its disposal - which the \
original takes from `CreateAgentSessionRuntimeResult`. `modes/print_mode` is the recorded run; this \
module supplies the live runtime behind its seams.",
    ),
    (
        "modes/rpc/host",
        "`modes/rpc/rpc-mode.ts`: the process half - the live session, session replacement and disposal. \
`modes/rpc/rpc_mode` is the protocol loop; this module supplies the runtime behind its traits.",
    ),
    (
        "modes/interactive/commands",
        "`modes/interactive/interactive-mode.ts`: the slash-command dispatch and each command's \
behaviour. Split out because the original's 7,381-line class holds the driver and 30 commands in one \
file, and one concept per file is this port's rule.",
    ),
    (
        "modes/interactive/header",
        "`modes/interactive/interactive-mode.ts`: `createBuiltInHeader` (logo, keybinding hints, \
changelog line) and `showLoadedResources` (the context/skill/prompt/extension block).",
    ),
    (
        "modes/interactive/bash_mode",
        "`modes/interactive/interactive-mode.ts` and `components/bash-execution.ts`: bash mode's `!` and \
`!!` parsing, execution and rendering path.",
    ),
    (
        "modes/interactive/image_attachment",
        "`modes/interactive/interactive-mode.ts` and `utils/image-process.ts`: clipboard images, dropped \
files and `@file` attachments, including the resize the original applies before a prompt.",
    ),
    (
        "modes/interactive/session_start",
        "`modes/interactive/interactive-mode.ts`: the startup session picker and the transcript store \
chosen from the CLI's flags.",
    ),
    (
        "modes/interactive/app_resources",
        "`core/resource-loader.ts`: the discovered resources bound to a live session and refreshed on \
reload. The original keeps this in the loader itself; the port separates the session-side binding.",
    ),
    (
        "extensions/js/modules",
        "`core/extensions/loader.ts`: the virtual-module resolver an extension's imports go through. Split \
out because resolution is a table and a path rule rather than part of the runner.",
    ),
    (
        "bin/dpi",
        "`main.ts` / `cli.ts`: the installable `dpi` binary. A binary is not a module of the package, so \
it has no path to map to; it parses the argument vector and hands it to `cli::entry`.",
    ),
    (
        "cli/config_command",
        "`package-manager-cli.ts`: `handleConfigCommand`, the `dpi config` subcommand's handler, which the \
original keeps in the same 1,272-line module as `handlePackageCommand`.",
    ),
    (
        "cli/mcp_command",
        "`extensions/mcp/cli.ts`: the process-side wrapper that turns the entry's `mcp` subcommand into \
`runMcpCommand`. Kept in `cli/` because every other subcommand's dispatcher lives there.",
    ),
    (
        "core/session_exporter",
        "`core/export-html/index.ts`: `exportSessionToHtml` over a live session. Split out because the exporter is a seam the hosts install, and the original keeps it beside the CLI's `exportFromFile` in one 700-line module.",
    ),
    (
        "core/agent_session/compactor",
        "`core/compaction/compaction.ts` and `core/agent-session.ts`: the model-backed compactor and branch summarizer. Split out because the decision logic is `core/compaction/` and this is the call that makes it, which the original keeps in the session class.",
    ),
    (
        "core/compaction/summarize",
        "`core/compaction/compaction.ts`: the summarization request and its message assembly. Split out because it is the single model call; the original's file also holds the cut-point search.",
    ),
    (
        "extensions/builtin",
        "`extensions/index.ts`: the built-in extension list with its `builtin`/`replaceable` flags. Split out because the original's four factories live in their own directories and only the list is new.",
    ),
    (
        "cli/export_assets",
        "`core/export-html/index.ts`: `getExportTemplateDir`, which the original resolves from `import.meta.dirname` or `DPI_PACKAGE_DIR`. Split out because a Rust crate has to find its own assets, which the TypeScript never does.",
    ),
    (
        "modes/interactive/components/settings_menu",
        "`modes/interactive/interactive-mode.ts` (`showSettingsSelector`) and `components/settings-selector.ts`: the `/settings` selector's values and callbacks. Split out because the original keeps the thirty reads in the mode class and the view in a component.",
    ),
    (
        "modes/interactive/components/auth_menu",
        "`modes/interactive/interactive-mode.ts` (`showOAuthSelector`, `showLoginAuthTypeSelector`, `showLoginProviderSelector`, `handleLoginCommand`): the login and logout menu chain. Split out because the menus are one concept and the original holds them in the mode class.",
    ),
    (
        "modes/interactive/components/session_menu",
        "`modes/interactive/interactive-mode.ts` (`showSessionSelector`) and `components/session-selector.ts`: the `/resume` picker and its two listings. Split out because the producers and callbacks are the mode's and the view is a component's.",
    ),
    (
        "modes/interactive/components/scoped_models_menu",
        "`modes/interactive/interactive-mode.ts` (`showModelsSelector`) and `components/scoped-models-selector.ts`: the `/scoped-models` state and callbacks. Split out for the same reason as `settings_menu`.",
    ),
    (
        "modes/interactive/components/managed_tool_status",
        "`modes/interactive/interactive-mode.ts` (`showManagedToolStatus`): the `fd`/`rg` status lines startup writes. Split out because the statuses are a startup step of their own.",
    ),
    (
        "cli/stdin_login_terminal",
        "`cli/auth-login.ts` and `main.ts`: `createProcessLoginTerminal` - the questions and the raw-mode secret read `dpi auth login` prompts through. Split out because the terminal a process runs on is a host facility, and the original builds it inline in its entrypoint.",
    ),
    (
        "modes/interactive/tmux_keyboard",
        "`modes/interactive/interactive-mode.ts` (`checkTmuxKeyboardSetup`): the startup probe that warns when tmux's extended-keys support would swallow modified keys. Split out because a capability probe of the host terminal is a host facility, and the original defines it inline among a thousand lines of interactive-mode plumbing.",
    ),
    (
        "extensions/js/module_loader",
        "`extensions/loader.ts` and `extensions/index.ts`: the original lets Node resolve and load an extension's imports, so nothing in it answers a specifier. This port runs the extension in QuickJS and must answer them itself, which is what this module is; no original module can host that because there is no Node at runtime.",
    ),
    (
        "extensions/js/type_erasure",
        "`extensions/loader.ts` and `extensions/index.ts`: the original hands a `.ts` extension to jiti, which transpiles it; this port has no Node at runtime, so the same erasure is done here over the parsed source. A whole original module cannot host it because nothing in the original is a type eraser.",
    ),
    (
        "core/tools/session_tool_context",
        "`core/agent-session.ts` and `core/extensions/runner.ts`: `createToolContext` - the context a tool's `execute` is handed (the model's limits, the live tool list, `executeTool`). Split out because a context is one concept, and the original builds it inline where the session and the runner each need one.",
    ),
    (
        "modes/interactive/components/extension_widget",
        "`modes/interactive/interactive-mode.ts` (`renderWidgetContainer`) and `core/extensions/runner.ts`: an extension's widget is a Component the original holds in the same realm and renders directly. Here the component lives in the extension's QuickJS heap, so it crosses as a render tree and this component asks for it on each draw. No original module can host that crossing because nothing in the original has to cross a boundary.",
    ),
    (
        "utils/debug_log",
        "`modes/interactive/interactive-mode.ts` and `utils/logger.ts`: where an extension's `console` output and a failed handler's diagnostic go. The original writes them to the real stderr, which in this port would print over the alternate screen, so they are appended to a file beside the agent directory instead. Split out because it is one host facility with two callers.",
    ),
];

/// Rust module *directories* whose files are all splits of one original module.
///
/// A directory entry stands for every file under it, which is what keeps a thirty-command split of
/// `interactive-mode.ts` from needing thirty near-identical exemptions. The same rules as
/// [`CONTRACT_MODULES`] apply: the reason names the original the files answer for, and the module must
/// be a concept the original holds inside one file rather than a module of its own.
pub const CONTRACT_PREFIXES: &[(&str, &str)] = &[
    (
        "modes/interactive/commands/",
        "`modes/interactive/interactive-mode.ts`: one file per slash command, split out of the \
        original's 7,381-line class. Each file names the command it ports and holds that command's \
        decision, so the split is by concept, not by line count.",
    ),
    (
        "modes/rpc/host/",
        "`modes/rpc/rpc-mode.ts`: the helpers the RPC host needs beyond the protocol loop - the bash \
        bridge and the transcript projection.",
    ),
];

/// The `dpi-ai` exports an `AiDispatch` exclusion needs and that the workspace does not have.
///
/// Measured, not asserted: every module excluded with [`Reason::AiDispatch`] imports from these, and
/// `tests/excluded.rs` fails if a module marked `AiDispatch` imports none of them, or if one of these
/// names has since been ported. That is what keeps the exclusion from being a convenient label for
/// work that was merely skipped.
///
/// All of them belong to one unported slice of `dpi-ai`: the `Models` collection and its refresh, the
/// provider auth types, the classifier and image contracts, and the `lazyStream`/`RetryPolicy`
/// plumbing. `dpi-ai`'s ported surface (`dpi-ai-core` plus the provider adapters) has none of them.
pub const MISSING_PI_AI: &[&str] = &[
    "ApiKeyAuth",
    "ApiKeyCredential",
    "ApiStreamOptions",
    "AuthCheck",
    "AuthContext",
    "AuthInteraction",
    "AuthOperationOptions",
    "AuthResult",
    "AuthType",
    "ClassifierContext",
    "ClassifierOptions",
    "ClassifierResult",
    "CredentialInfo",
    "CredentialStore",
    "ImagesOptions",
    "LoginOptions",
    "ModelAuth",
    "ModelTypeMap",
    "ModelsApiStreamOptions",
    "ModelsClassifierOptions",
    "ModelsDeferredCancelOptions",
    "ModelsDeferredFetchOptions",
    "ModelsError",
    "ModelsImagesOptions",
    "ModelsRefreshOptions",
    "ModelsRefreshResult",
    "ModelsRequestTransforms",
    "ModelsSimpleStreamOptions",
    "ModelsStore",
    "ModelsStoreEntry",
    "ModelsStoreOperationOptions",
    "MutableModels",
    "OAuthAuth",
    "OAuthCredentials",
    "OAuthLoginCallbacks",
    "ProviderClassifier",
    "ProviderImages",
    "RefreshModelsContext",
    "createModels",
    "getModelType",
    "isModelType",
    "lazyStream",
];

/// Why an original module is not in this crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// It imports `@earendil-works/pi-tui`, directly or through a module that does.
    Tui,
    /// It imports `@earendil-works/pi-codemode`, directly or through a module that does.
    Codemode,
    /// It needs `dpi-ai`'s dispatch facade or auth types, neither of which is ported.
    AiDispatch,
    /// It needs an npm package that has no Rust counterpart and no portable replacement here, such
    /// as a native/WASM image library. The translator lists which package, so the exclusion stays a
    /// fact rather than a judgement.
    NativeModule,
    /// It exists only because of the JavaScript runtime: a module or asset loading boundary (lazy
    /// `import()`, a Bun/Node `.wasm` loader), a process entrypoint that sets `process.title`,
    /// `process.env` and `process.emitWarning`, or the npm HTTP stack (undici). Rust links statically,
    /// has no module init order, and configures its runtime elsewhere, so there is nothing to port -
    /// not "not yet", but "no counterpart". Whatever portable logic these files reach is ported and
    /// named in this list: `bun/restore-sandbox-env` is, which is why its callers are shims.
    JsRuntime,
}

pub use diagnostics::{DiagnosticLevel, ResourceCollision, ResourceDiagnostic, ResourceType};
pub use event_bus::{
    EventBus, EventBusController, EventHandler, EventHandlerFuture, InMemoryEventBus, Unsubscribe,
    create_event_bus,
};
pub use messages::{
    BRANCH_SUMMARY_PREFIX, BRANCH_SUMMARY_SUFFIX, BashExecutionMessage, BranchSummaryMessage,
    COMPACTION_SUMMARY_PREFIX, COMPACTION_SUMMARY_SUFFIX, CodingAgentRole,
    CompactionSummaryMessage, CustomMessage, MessageContent, convert_to_llm,
};
pub use output_guard::{
    OutputGuard, flush_raw_stdout, is_stdout_taken_over, restore_stdout, take_over_stdout,
    write_raw_stdout, write_stdout,
};
pub use timings::{Timing, TimingLabel, Timings};

pub use abort::{Aborted, operation_signal, race_with_abort_signal};
pub use ansi::{SplitIncompleteAnsi, split_incomplete_ansi_suffix, strip_ansi};
pub use child_process::{
    ChildProcessResult, ChildStdio, SpawnOptions, SyncOutput, spawn_process, spawn_process_sync,
    wait_for_child_process,
};
pub use config::{
    DEFAULT_APP_NAME, DEFAULT_CONFIG_DIR_NAME, DEFAULT_PACKAGE_NAME, DEFAULT_SHARE_VIEWER_URL,
    DEFAULT_VERSION, DpiConfig, ENV_PACKAGE_DIR, ENV_SELF_UPDATE_COMMAND, ENV_SHARE_VIEWER_URL,
    InstallChange, InstallMethod, InstallRuntime, MIRRORED_VERSION, NpmInstall, PackageInfo,
    PackageJson, SelfUpdateCommand, SelfUpdateCommandStep, SelfUpdatePackageTarget,
    detect_install_change, detect_install_method, expand_tilde_path, find_node_package_dir,
    get_agent_dir, get_auth_path, get_bin_dir, get_bundled_interactive_asset_path,
    get_changelog_path, get_configured_self_update_argv, get_crate_dir, get_custom_themes_dir,
    get_debug_log_path, get_docs_path, get_entrypoint_package_dir, get_examples_path,
    get_export_template_dir, get_global_package_roots, get_inferred_npm_install,
    get_interactive_assets_dir, get_models_path, get_package_dir, get_package_json_path,
    get_prompts_dir, get_readme_path, get_self_update_command, get_self_update_command_for_method,
    get_self_update_unavailable_instruction, get_sessions_dir, get_settings_path,
    get_share_viewer_url, get_themes_dir, get_tools_dir, get_update_instruction,
    is_managed_by_global_package_manager, is_self_update_path_writable,
    make_configured_self_update_command, make_self_update_command, make_self_update_command_step,
    read_command_output, read_command_output_required, resolve_share_viewer_url,
};
pub use defaults::{DEFAULT_THINKING_LEVEL, THINKING_LEVEL_OPTIONS};
pub use dpi_manifest::{DpiManifest, parse_dpi_manifest, read_dpi_manifest};
pub use experimental::{ENV_EXPERIMENTAL, are_experimental_features_enabled, experimental_enabled};
pub use file_mutation_queue::with_file_mutation_queue;
pub use json::strip_json_comments;
pub use mime::{detect_supported_image_mime_type, detect_supported_image_mime_type_from_file};
pub use model_config::{
    ModelConfig, check_models_config, format_validation_path, models_config_schema,
};
pub use output_accumulator::{
    AccumulatorFinished, FullOutput, OutputAccumulator, OutputAccumulatorOptions, OutputSnapshot,
    SnapshotOptions,
};
pub use output_files::{
    OutputFileResult, OutputFileStream, create_output_file_stream, write_output_file,
};
pub use path_utils::{expand_path, path_exists, resolve_read_path, resolve_to_cwd};
pub use preferred_providers::{PREFERRED_PROVIDER_IDS, compare_providers, is_preferred_provider};
pub use provider_matching::{ProviderIdentity, find_matching_providers};
pub use radius::{
    DEFAULT_RADIUS_GATEWAY, ENV_RADIUS_GATEWAY, RADIUS_MCP_URL, RADIUS_PROVIDER_ID,
    get_radius_gateway_url, normalize_radius_gateway_url, resolve_radius_gateway_url,
};
pub use resolve_config_value::{
    ConfigValueCache, ConfigValueError, ConfigValueReference, EnvValues, TemplatePart,
    get_config_value_env_var_name, get_config_value_env_var_names,
    get_missing_config_value_env_var_names, is_command_config_value, is_config_value_configured,
    resolve_config_value_or_throw, resolve_config_value_uncached,
};
pub use settings_defaults::{
    DEFAULT_MAX_AGENT_RETRY_DELAY_MS, SETTINGS_DEFAULTS, SettingsDefaults,
};
pub use settings_schema::{
    MODEL_THINKING_LEVELS, check_settings, settings_schema, settings_schema_json,
};
pub use shell::{
    CommandTransport, POWERSHELL_ARGS, ShellConfig, ShellError, get_power_shell_config,
    get_shell_config, get_shell_env, kill_process_tree, kill_tracked_detached_children,
    sanitize_binary_output, track_detached_child_pid, untrack_detached_child_pid,
};
pub use sleep::{SleepAborted, sleep};
pub use text::{SplitBom, split_bom, strip_bom};
pub use truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, GREP_MAX_LINE_LENGTH, TruncatedBy, TruncatedLine,
    TruncationOptions, TruncationResult, format_size, slice_head, slice_tail, truncate_head,
    truncate_line, truncate_tail,
};
pub use typebox::{Annotations, ErrorParams, MAX_SAFE_INTEGER, Property, Schema, SchemaError};

pub use dpi_ai_core::CancelToken;

pub use mcp_servers::{
    LIST_MCP_RESOURCE_TEMPLATES_TOOL, LIST_MCP_RESOURCES_TOOL, McpExposure, McpServerConfig,
    McpServerRegistry, READ_MCP_RESOURCE_TOOL, RegisteredMcpServer, create_tool_name_matcher,
    get_mcp_tool_exposure, is_mcp_tool_name, pattern_matches, validate_mcp_server_config,
};
pub use radius_mcp::{RadiusMcpServerPlan, free_name, normalize_url, plan_radius_mcp_server};
pub use session_cwd::{
    MissingSessionCwdChoice, MissingSessionCwdError, MissingSessionCwdOption, SessionCwdIssue,
    SessionCwdSource, assert_session_cwd_exists, format_missing_session_cwd_error,
    format_missing_session_cwd_prompt, get_missing_session_cwd_issue,
    get_missing_session_cwd_options,
};
pub use trust_manager::{
    CONFIG_DIR_NAME, ProjectTrustDecision, ProjectTrustOption, ProjectTrustStore,
    ProjectTrustStoreEntry, ProjectTrustUpdate, TrustStoreError, get_project_trust_options,
    get_project_trust_parent_path, has_trust_requiring_project_resources,
};

pub use cli::auth_terminal::{
    AuthOutput, LOGIN_CANCELLED, LoginCancelled, LoginQuestionFuture, LoginSecretFuture,
    LoginTerminal, ProcessLoginTerminal, SecretChunk, SecretChunkFuture, SecretEvent, SecretInput,
    SecretSource,
};
pub use core::auth_guidance::{
    format_no_api_key_found_message, format_no_model_selected_message,
    format_no_models_available_message, get_provider_login_help,
};
pub use core::footer_data_provider::{
    BranchSubscription, FooterDataProvider, GitPaths, ReadonlyFooterDataProvider, find_git_paths,
    git_symbolic_ref, is_windows_mounted_repo_path, resolve_git_branch, resolve_git_branch_with,
    should_poll_git_head,
};
pub use modes::interactive::external_editor::{
    ExitStatus, ExternalEditorError, ExternalEditorOptions, ExternalEditorResult,
    edit_in_external_editor,
};
pub use modes::interactive::model_search::{
    ModelSearchItem, get_distinct_model_name, get_model_search_text, get_model_selector_search_text,
};
pub use modes::rpc::jsonl::{JsonlLineReader, serialize_json_line, serialize_json_object_line};
pub use utils::clipboard_command::{
    ClipboardCommandOptions, ClipboardError, DEFAULT_MAX_BUFFER_BYTES, DEFAULT_TIMEOUT_MS,
    DRAIN_GRACE, run_clipboard_command,
};
pub use utils::dpi_user_agent::get_dpi_user_agent;
pub use utils::flush_stdout::{
    FlushTimeout, STDOUT_FLUSH_TIMEOUT_MS, flush_stdout, flush_stdout_with_timeout,
};
pub use utils::frontmatter::{ParsedFrontmatter, parse_frontmatter, strip_frontmatter};
pub use utils::fs_watch::{
    FS_WATCH_RETRY_DELAY_MS, PathRevision, WatchError, Watcher, WatcherHost, close_watcher,
    fs_watch_retry_delay, path_revision, watch_with_error_handler,
};
pub use utils::open_browser::{
    BrowserPlatform, browser_command, host_browser_platform, open_browser,
};
pub use utils::paths::{
    PathInputOptions, PathPlatform, canonicalize_path, format_path_relative_to_cwd_or_absolute,
    get_cwd_relative_path, get_file_revision, get_path_comparison_key, host_path_platform,
    is_local_path, is_path_within, normalize_path, normalize_windows_shell_path, paths_equal,
    resolve_path, separator, shorten_home_path,
};
pub use utils::terminal_question::{
    QuestionAnswer, QuestionError, QuestionFuture, QuestionSource, question_terminal,
};
pub use utils::tools_manager::{
    DOWNLOAD_TIMEOUT_MS, EnsuredTool, HostTarget, NETWORK_TIMEOUT_MS, Tool, ToolError, ToolStatus,
    ToolStatusKind, command_exists, download_file, download_tool, ensure_tool,
    extract_tar_gz_archive, extract_zip_archive, find_binary_recursively, get_latest_version,
    get_release_target, get_tool_path, is_offline_mode_enabled, parse_release_tag,
    status_kind_json, tools_user_agent,
};
pub use utils::windows_self_update::{
    QUARANTINE_DIR_NAME, QuarantineOutcome, cleanup_windows_self_update_quarantine,
    get_quarantine_root, loaded_shared_objects_in_package_dir,
    quarantine_windows_native_dependencies,
};
pub use utils::wsl::{env_marks_wsl, is_wsl, kernel_marks_wsl};
pub use utils::yaml::{YamlError, parse_yaml};

pub use bun::restore_sandbox_env::{
    PROC_SELF_ENVIRON, parse_sandbox_environ, restore_sandbox_env, restored_sandbox_env,
};
pub use core::client_identity::{get_client_identity, load_client_identity};
pub use core::extensions::dpi_ai_extension_view::{StringEnumOptions, string_enum};
pub use experimental::source_resolver::{
    ALIAS_PREFIX, SourceAlias, SourceResolverError, match_alias, parse_source_aliases,
    resolve_source_path, resolve_source_specifier,
};
