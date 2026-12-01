// The transactional tracker's operations, its applier, and the pending queue a slow consumer folds through.
//
// The original is `src/delta`, a Delta library both Chord and Durable depend on. Two halves are ported here,
// the ones the foundation's watches need:
//
// * [`op`]: the operation vocabulary and its applier, with the prototype-chain segments refused and an
//   array index that may append exactly one past the end;
// * [`pending`]: the pending queue, which folds a backlog of ops into the newest value per leaf, and past
//   10,000 ops becomes "replace with the current value";
// * [`pieces`]: the array overlay's piece list, which the tracker's array drafts are made of;
// * [`diff`]: the structural diff, the ops that turn one revision into another (a derive's and a
//   framed source's frames carry them);
// * [`tracker`]: the copy-on-write tracker - drafts, `prepare`/`adopt`, `append_text` - and the ops a
//   commit emits. `docs/STATUS.md` lists what its first cut leaves out.
//
// Not ported yet: the wire encoder/decoder (`encode`/`decode` with the path dictionary). It belongs
// to the link slice, and the driver a watch delivers ops for is the tracker.

pub mod diff;
pub mod op;
pub mod pending;
pub mod pieces;
pub mod tracker;

pub use diff::diff_revisions;

pub use op::{
    Op, OpError, Path, RESERVED_SEGMENTS, Seg, apply, apply_immutable, assert_safe_path, is_base,
    is_replace,
};
pub use pending::{MAX_PENDING_OPS, PendingOps, PendingTake};
pub use tracker::{Change, Draft, Prepared, Tracker, TrackerError};
