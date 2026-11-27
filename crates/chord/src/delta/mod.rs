// The transactional tracker's operations, its applier, and the pending queue a slow consumer folds through.
//
// The original is `src/delta`, a Delta library both Chord and Durable depend on. Two halves are ported here,
// the ones the foundation's watches need:
//
// * [`op`]: the operation vocabulary and its applier, with the prototype-chain segments refused and an
//   array index that may append exactly one past the end;
// * [`pending`]: the pending queue, which folds a backlog of ops into the newest value per leaf, and past
//   10,000 ops becomes "replace with the current value".
//
// Not ported yet: the tracker itself (`tracker.ts`, 2,319 lines: drafts, copy-on-write, `prepare`/`adopt`,
// `append_text`), the structural diff (`diff.ts`, 525 lines), and the wire encoder/decoder
// (`encode`/`decode` with the path dictionary). They belong to the documents and link slices, and the
// driver a watch delivers ops for is the tracker. See `docs/STATUS.md`.

pub mod op;
pub mod pending;
pub mod pieces;
pub mod tracker;

pub use op::{
    Op, OpError, Path, RESERVED_SEGMENTS, Seg, apply, apply_immutable, assert_safe_path, is_base,
    is_replace,
};
pub use pending::{MAX_PENDING_OPS, PendingOps, PendingTake};
pub use tracker::{Change, Draft, Prepared, Tracker, TrackerError};
