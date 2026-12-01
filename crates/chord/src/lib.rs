//! Chord: objects that live in several processes and keep running while their plugins reload.
//!
//! The port follows `packages/chord/docs/`: [`design.md`](../docs/design.md) states the rules,
//! [`slices.md`](../docs/slices.md) the order they are built in, and this crate's `docs/STATUS.md`
//! says where the port stopped and what the next slice is.
//!
//! ## Module map
//!
//! Foundation, in dependency order (the same order the slices build in):
//!
//! | Module | The original | What it is |
//! | --- | --- | --- |
//! | [`json`] | `src/json.ts` | strict JSON: copying, checking |
//! | [`cache`] | `WeakMap` uses | identity caches keyed by their owner |
//! | [`context`] | `src/context`, design §8 | the per-call context: cancellation, telemetry, values |
//! | [`data`] | `src/data` | errors, failure causes, principals, params, checks |
//! | [`contracts`] | `src/contracts` | object types: declarations, snapshots, fingerprints, evolution |
//! | [`delta`] | `src/delta` | the transactional JSON tracker's operations and applier |
//! | [`watch`] | `src/watch.ts` | the one watch lifecycle, shared with Durable |
//! | [`documents`] | `src/documents` | document definitions, slots, transactions, address sources |
//!
//! Not yet ported: the host (`src/host`, the largest module), links and relays (`src/link`), the
//! store (`src/store`), state, jobs, registries, and the Node components. The documents layer is in
//! memory only: persisted documents, jobs' staged changes and table writes need the store. See
//! `docs/STATUS.md`.
//!
//! ## Conventions this crate inherits from the design
//!
//! * Tagged unions for every state and result, each carrying exactly its own fields. A `ChordError`'s
//!   code carries its reason, so a code/reason pairing the wire refuses cannot be built.
//! * Context last: required arguments, then the context, then optional arguments.
//! * Values are plain data and immutable by convention: never copied, frozen or walked to enforce
//!   it. The one exception the design allows is a trust boundary that says so.
//! * Caches are keyed by their owner and hold the owner weakly, which is what a JavaScript
//!   `WeakMap` is; [`cache`] says how a `WeakMap` maps onto Rust and every cache here is tested for
//!   eviction.
//! * A cache hit costs no work a decision did not ask for, and counted work is counted through the
//!   caller's context ([`metrics`]): `chord.data.walks`, `chord.data.validations`,
//!   `chord.data.compilations`.

pub mod cache;
pub mod context;
pub mod contracts;
pub mod data;
pub mod delta;
/// Documents, transactions and the slots they rest on (`src/documents`).
pub mod documents;

pub mod json;
pub mod metrics;
/// State: `src/state`. Dependents, sources, the batch, framed sources and derives.
pub mod state;
pub mod watch;

pub use context::{
    AbortController, AbortReason, AbortSignal, Context, ContextKey, background_context,
    create_context_key, todo_context, with_abort_signal, with_cancel, with_context_value,
    with_telemetry, without_abort_signal,
};
pub use data::{
    ChordError, FailureCause, InvalidReason, PluginError, Principal, PrincipalKeyFunction,
    forbidden, invalid, is_chord_error,
};
pub use json::{JsonObject, JsonValue, as_object, copy_json, is_json_value};
