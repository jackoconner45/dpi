// The JavaScript extension host: one QuickJS VM per extension, on its own OS thread.
//
// This is the dynamic half of the extension story. A compiled extension implements [`Extension`]
// directly; a JavaScript one is wrapped in a thread that owns its QuickJS context and answers events
// with replies. The dispatcher cannot tell them apart, which is the point.
//
// ## Why a thread per extension
//
// Two constraints leave no other option:
//
//   * `rquickjs::Context` and every value from it are `!Send - they are bound to the thread that
//     created them. [`Extension`] is `Send + Sync`, so a context cannot be held directly.
//   * QuickJS has no preemption. A handler such as `while (true) {}` holds its thread until the
//     engine's interrupt handler fires, so running extensions on a tokio worker would stall
//     unrelated tasks.
//
// Each extension therefore gets a `std::thread` with its own `Runtime` and `Context`, and Rust sees
// only a channel handle. This is the same conclusion `dpi-codemode`'s VM reaches, for the same reasons.
//
// Isolation is per-extension: two extensions cannot see each other's globals, and a crash in one is
// reported against its own name. dpi's extensions share module instances because Node caches modules,
// so a pair of extensions that deliberately share module state would behave differently - that is a
// documented deviation rather than an oversight, and it is the safer default: an extension cannot
// corrupt another's registration table.
//
// ## What crosses the boundary
//
// One JSON value in, one JSON value out, per event. [`ExtensionEvent`] already serializes to the
// original's wire object, and [`ExtensionReply`] deserializes from it, so the marshalling is the
// types' own work rather than a translation layer. The JS prelude keeps the handler table, so Rust
// sends an event and asks "what does this extension say about it" without knowing how many handlers
// are registered for it.
//
// ## Async handlers
//
// dpi's handlers are `Promise`-returning. The prelude awaits every handler and the host drains
// QuickJS's job queue until the returned promise settles, so `async` handlers, `await` inside them,
// and a rejected promise surfacing as a reported error all behave as they do upstream.

pub mod ai_stream;
pub mod api;
pub mod completions;
pub mod engine;
pub mod fetch_bridge;
pub mod module_loader;
pub mod modules;
pub mod provider_bridge;
pub mod registry;
pub mod tool_bridge;
pub mod type_erasure;

// The extension render tree's converter: the JSON a renderer answers, rebuilt as `dpi_tui`
// components. Declared here, beside the bridge that produces the tree, rather than under the
// interactive components - a module's file belongs next to the `mod` that declares it, which is what
// `tests/excluded.rs` checks.
pub mod extension_render_tree;

pub use api::{ApiDiagnostic, DeferredMember, HostBridge, Notification};
pub use engine::{JsExtension, JsLoadError};
pub use registry::{DispatchOutcome, ScriptedExtensions};
