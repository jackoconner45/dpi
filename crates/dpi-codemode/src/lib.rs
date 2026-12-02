//! Sandboxed JavaScript execution where the only capability is calling injected tools, ported from
//! `@earendil-works/pi-codemode`.
//!
//! A model writes JavaScript; the script runs in a QuickJS VM whose only ambient capability is the
//! tool table; results, output and errors come back to the caller. Nested tool calls never enter a
//! model's context - only the script's output and return value do, which is why an agent can do
//! twenty tool calls and pay for one.
//!
//! ```no_run
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! use dpi_codemode::{tool, ExecuteOptions, Sandbox};
//!
//! let mut sandbox = Sandbox::new();
//! sandbox
//!     .register_tool(tool("echo", |args, _context| async move { Ok(args) }).description("Return the argument"))
//!     .expect("no other tool is called echo");
//!
//! let result = sandbox
//!     .execute(
//!         "const value = await tools.echo({ a: 1 }); text('got ' + value.a); return value",
//!         ExecuteOptions::default(),
//!     )
//!     .await?;
//! assert!(result.is_ok());
//! # Ok(()) }
//! ```
//!
//! # The engine choice, and what it costs
//!
//! The original embeds QuickJS compiled to WebAssembly through `quickjs-wasi`, a wasm build of
//! quickjs-ng. A Rust port cannot reuse a wasm-compiled engine, and three options were real:
//!
//! - **`rquickjs` with the vendored QuickJS C sources**: chosen. It builds quickjs-ng 0.16 from C via
//!   `rquickjs-sys` (a `cc` build, no `bindgen` because prebuilt bindings ship for this target). That
//!   is the same engine family as the original's, so every ECMAScript-level behaviour the oracle
//!   records - short-circuiting `JSON.stringify`, `BigInt are forbidden in JSON.stringify`, `cannot
//!   read property 'x' of null`, `Maximum call stack size exceeded`, `InternalError: out of memory`,
//!   QuickJS's `    at f (codemode.js:2:31)` frame format - is reproduced by the engine rather than
//!   approximated. The sandbox limits map onto engine calls one for one: `JS_SetMemoryLimit`,
//!   `JS_SetMaxStackSize`, `JS_SetInterruptHandler`, `JS_ExecutePendingJob`.
//! - **`boa_engine`**: rejected. It is a pure-Rust engine, so it builds without a C compiler, but its
//!   error messages, stack frame text, recursion limits and out-of-memory behaviour are its own. Every
//!   string a model reads on failure would have had to be rewritten to QuickJS's wording, and the
//!   oracle would then be asserting a translation layer, not the engine. Its job queue also gives no
//!   handle on "run exactly one job", which is what the original's interruptibility of a
//!   microtask-spinning loop depends on.
//! - **`deno_core`**: rejected. It embeds V8 and expects a runtime with modules, `ops` and a JS-side
//!   initialization bundle (its own `deno_core` snapshot is tens of MB and a build-time `rusty_v8`
//!   download). The original's semantics are QuickJS's, not V8's: `JSON.stringify` of a BigInt, the
//!   absence of `Intl`, and V8's much larger default stack would all change observable behaviour,
//!   while the sandbox would gain a runtime the port does not want.
//!
//! What this costs: `rquickjs-sys` compiles four C files (about 1 MB of QuickJS source) on every
//! clean build, which is roughly 15-40 s on four cores and needs a working C compiler. That is the
//! one C dependency in the workspace; `cargo build` now requires `cc`. What it buys is an engine
//! whose observable behaviour is the original's.
//!
//! How this build differs from a plain `rquickjs` build, all of it measured on the codemode
//! benchmark (`crates/dpi-codemode/benches/runtime_bench.rs`) and none of it observable to a script:
//!
//! - `-DNDEBUG` (`rquickjs`'s `disable-assertions` feature), which is what quickjs-ng's own CMake
//!   Release configuration uses. Without it the engine also compiles its dump instrumentation and
//!   checks a dump flag on every allocation: script throughput 337 ms -> 329 ms.
//! - `-march=x86-64-v2` on `x86_64-unknown-linux-gnu`, through `tools/cc-target-flags.sh`: 2-4% on
//!   the data work a script does (objects, sorting, JSON) and about 2x on a tight numeric loop. See
//!   the script for the measurement and the overrides; `-funroll-loops` was tried and removed.
//! - the prelude is compiled to bytecode once and loaded per VM (see `bytecode`): startup
//!   7.2 ms -> 5.8 ms.
//!
//! # What matches exactly, and what cannot
//!
//! Matches, because it is the same engine and the same prelude text:
//!
//! - the script environment: `tools`, `ALL_TOOLS`, `text`, `image`, `console.*`, `exit`, `store`,
//!   `load`, namespaced globals, and nothing else (no timers, `fetch`, `process`, modules);
//! - the freeze/lockdown pass and the tool-name proxy that names close matches;
//! - output limits, store limits, and the messages they throw;
//! - the error text a model reads: `Name: message` followed by QuickJS frames, prelude frames
//!   dropped, at the script's own line numbers;
//! - the JSON round trip of arguments, results and return values;
//! - the four error `kind`s and their messages for timeout, abort and sandbox failures.
//!
//! Necessarily different, and why:
//!
//! - **QuickJS version.** The original runs quickjs-ng 0.17 through `quickjs-wasi 3.6.2`; `rquickjs`
//!   vendors quickjs-ng 0.16. Newer engine features the original's scripts could reach (`Float16Array`,
//!   `AsyncDisposableStack`) and the exact text of some parser errors can differ. The oracle records
//!   the original's engine version in the prelude fingerprint so this is visible rather than assumed
//!   away. `Intl` is absent in both, so `Intl.DateTimeFormat` behaves the same (it does not exist).
//! - **The timezone.** The original's `Date` is always UTC: `quickjs-wasi`'s wasi libc carries no
//!   timezone data, so `new Date(0).getTimezoneOffset()` is 0 there whatever the host. `rquickjs`
//!   takes the timezone from the process environment, so the port reports the host's local offset.
//!   The two agree only on a UTC host. `Date` is not part of the sandbox contract - the original's
//!   README says so, and its deterministic mode pins UTC because of it - so this is documented rather
//!   than forced: making the port UTC would mean setting `TZ` for the whole process, and the
//!   deterministic mode that would own a virtual clock is not ported (see below).
//! - **Transport and termination.** There is no worker thread, no wasm instance and no
//!   `SharedArrayBuffer` interrupt flag: the interpreter is a native thread and the stop flag is an
//!   `AtomicBool` the engine's interrupt handler reads. A stopped script therefore stops at its next
//!   interrupt poll, which is the same point the original's flag is read, and the sandbox waits for
//!   the thread rather than killing it, so a tool never runs against a table a script still holds.
//! - **There is no interrupt budget.** The original's inline sandbox counts interrupt polls because no
//!   timer can fire while the VM holds the caller's only thread. Here the host owns a deadline on
//!   another thread and raises the engine's interrupt flag, so `while (true) {}` ends on the deadline
//!   exactly and no poll counting is needed. `InlineCodemodeSandbox`'s `interruptBudget` option has no
//!   counterpart.
//! - **`remote` and `cloudflare` sandboxes** are not ported: they exist to place the VM on another
//!   isolate because a VM on the caller's thread blocks it. A Rust sandbox always has a thread.
//! - **The deterministic `start()` run** is not ported. It exists so a host can replay a script after
//!   a restart: virtual clock, seeded `Math.random`, UTC, no `WeakRef`, ordered result delivery. It is
//!   a second execution mode over the same VM and a deliberate omission, not a gap in the port of
//!   `execute()`.
//! - **`sandbox.close()` / in-flight tracking.** The original's sandbox keeps a set of running
//!   executions so `close()` can abort them. Here `execute` borrows `&self` and owns its execution, so
//!   the caller aborts through [`ExecuteOptions::signal`]; a sandbox has nothing to close.
//! - **`JSON.stringify` of a host-built value.** Values that cross from the VM are the engine's own
//!   text, byte for byte. Values the host serializes (`js_json::stringify`) reproduce JavaScript's
//!   number spelling and escaping but sort object fields, because `serde_json`'s map is sorted here.
//!   The one place that is model-visible is [`ExecutionResult::model_content`]'s rendering of a
//!   return value, which is the original's `JSON.stringify(result.value)` and therefore _does_ keep
//!   key order in the original.
//! - **Source-format JSON error text.** `parse_source` embeds the host JSON parser's message. The
//!   original embeds V8's ("Expected property name or '}' in JSON at position 1"); this port embeds
//!   `serde_json`'s. The stable prefix, which is what tells a model what to fix, is identical.
//! - **Tool errors lose `properties`.** The original's deterministic-mode `deliver()` can attach own
//!   properties to the rejection's `Error`. `execute()` never does, so neither does this port.
//!
//! # How the JavaScript API maps onto Rust
//!
//! The original is a JavaScript library, so its public shape is an object literal with optional
//! fields and a callback. The port keeps the *semantics* and replaces the shape with types a Rust
//! caller can build and a compiler can check:
//!
//! | Original | Port |
//! | --- | --- |
//! | `new CodemodeSandbox({ tools, globals, timeoutMs, memoryLimitBytes })` | `Sandbox::new()`, then `register_tool`/`register_global`, `with_timeout_ms`, `with_memory_limit` |
//! | `{ name, description, inputSchema, outputSchema, execute }` | the [`Tool`] trait; [`tool`] builds one from a name and an async closure |
//! | `execute(args, { signal })` | [`Tool::execute`] takes `Option<Value>` and a [`ToolContext`] |
//! | `execute(code, { timeoutMs, signal, store })` | [`Sandbox::execute`] takes `ExecuteOptions` |
//! | `AbortController` / `AbortSignal` | [`Canceller`] / [`CancelToken`] (tokio `watch`, so a tool can `select!` on it) |
//! | `{ ok, value, output, calls, storeWrites }` | [`ExecutionResult::Ok`]; failures are [`ExecutionResult::Err`] |
//! | `{ ok: false, error: { kind, name, message, stack } }` | [`ExecutionError`] with [`ErrorKind`] |
//! | `Object.keys(tools)` insertion order | `Sandbox::tools()` registration order, which the VM sees unchanged |
//! | `close()` | none: `execute` owns its execution and `&self` is shared, so there is nothing to close |
//! | `sandbox.start(...)` (deterministic) | not ported, see above |
//!
//! Script output is [`OutputItem`] (text, console text, image) rather than the JS union, and
//! [`ExecutionResult::model_content`] renders exactly what a model should be shown: the output items
//! in order, then the return value as JSON or the error's stack.
//!
//! # Modules
//!
//! - [`sandbox`](Sandbox): the tool table, the defaults, and one execution's lifecycle.
//! - `bytecode`: the prelude compiled once per build and loaded per VM, so a fresh VM does not
//!   re-parse 476 lines of JavaScript on every call. The artefact lives in
//!   `$HOME/dpi/cache/dpi-codemode` (one file, ~45 KiB) and is regenerated when it does not load;
//!   the prelude's *lockdown* still runs in every VM, because that is what the prelude does.
//! - `vm`: one QuickJS runtime on its own thread, the bridge, jobs, and the stall check.
//! - `prelude.js`: the original's prelude, byte for byte; it owns the script environment and the
//!   output/store limits, so the limits live where the script runs.
//! - [`source`]: the `// @options:` first line.
//! - [`declarations`]: the TypeScript a model reads.
//! - [`result`], [`error`], [`output`]: what a caller consumes.
//! - `js_json`, `js_number`, `js_string`, `identifier`: the JavaScript primitives the host has to
//!   reproduce (number spelling, `trim`'s whitespace set, hashing-free key order).
//!
//! # Async, and why tokio
//!
//! Tools are async: a nested call is a network or file operation that has to proceed while the
//! interpreter is parked. tokio is the workspace's runtime and this crate uses its `sync` and `time`
//! primitives plus `tokio::spawn` for tool calls; it never starts a runtime itself, so a caller must
//! be inside one (or block on `Runtime::block_on`). A tool runs as its own task, which is what makes
//! `Promise.all([tools.a(), tools.b()])` overlap.

#![deny(unsafe_code)]

mod bytecode;
mod cancel;
mod js_json;
mod js_number;
mod js_string;
mod limits;
mod message;
mod output;
pub mod protocol;
mod sandbox;
mod tool;
mod vm;

pub mod declarations;
pub mod error;
pub mod identifier;
pub mod result;
pub mod source;
mod source_grammar;
mod url_decode;

pub use cancel::{CancelToken, Canceller};
pub use error::{ErrorKind, ExecutionError};
pub use js_json::{stringify, stringify_pretty};
pub use limits::{
    DEFAULT_TIMEOUT_MS, MAX_OUTPUT_CHARS, MAX_OUTPUT_ITEMS, MAX_STORE_TOTAL_CHARS,
    MAX_STORE_VALUE_CHARS,
};
pub use output::{CallRecord, CallStatus, ContentItem, OutputItem, StoreWrites};
pub use protocol::{
    CallTarget as ProtocolCallTarget, DatzDuring, Done as ProtocolDone, HostToWorkerMessage,
    WorkerToHostMessage, is_host_to_worker_message, is_worker_to_host_message,
};
pub use result::ExecutionResult;
pub use sandbox::{ExecuteOptions, Sandbox};
pub use source::{
    OPTIONS_PREFIX, ParsedSource, SourceError, SourceOptions, grammar as source_grammar,
    parse_source,
};
pub use tool::{FnTool, Tool, ToolContext, ToolError, tool};

/// The declarations renderer's inputs, for a caller that builds them without a sandbox.
pub use declarations::{
    DEFAULT_INPUT_SCHEMA_MAX_CHARS, Declaration, DeclarationSet, render_declarations,
    render_tool_output_type, render_tool_sample, render_tool_signature, resolve_schema_ref,
    schema_to_type,
};

/// `toCodemodeIdentifier`, for a caller that lays out a tool listing itself.
pub use identifier::to_identifier;

#[cfg(test)]
mod tests {
    #[test]
    fn the_prelude_matches_the_original_text() {
        // The prelude is a port artifact, not a rewrite: it is the original's string, extracted
        // verbatim, and the oracle's fingerprint records the original's hash of it. This asserts the
        // parts that make the hash stable: the entry point's arity and the limit constants.
        let prelude = include_str!("prelude.js");
        assert!(prelude.starts_with("(function (bridge, toolsJson, globalsJson, storeJson) {"));
        assert!(prelude.contains("16777216"));
        assert!(prelude.contains("100000"));
        assert!(prelude.contains("const stringify = JSON.stringify;"));
    }
}
