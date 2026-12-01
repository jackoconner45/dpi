// State: how values change, are computed from each other, and reach their watches.
//
// The original is `src/state` (10 files, 1,265 lines). Reading order: [`dependents`] (who is marked
// when a source changes), [`watchable`] (a source, its watches and subscribers, and constants),
// [`batch`] (one commit's adoptions, frames, flushes and deferred changes), [`framed`] (a source its
// owner sets whole), [`derive`] (a value computed from sources).
//
// Not ported in this slice: `native-source.ts` and `writable.ts` (a `writable`'s `set` needs the
// attempt that owns it, which is the host slice's `WritableOwner`), and `internal.ts`/`index.ts`,
// whose re-export lists this module's own tree is.

pub mod batch;
pub mod dependents;
pub mod derive;
pub mod framed;
pub mod watchable;

pub use batch::{Batch, BatchError, Delivered};
pub use dependents::{Dependent, Dependents, Visited};
pub use derive::{Derive, Input, map_shared};
pub use framed::{FramedOwner, FramedSource};
pub use watchable::{Constant, Readable, Source, Subscriber, WatchHandle, WatchStart, constant};
