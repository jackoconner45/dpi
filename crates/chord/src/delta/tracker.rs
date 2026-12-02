// The copy-on-write value tracker: a draft of a tracked value, the ops its commit emits, and the
// ownership handover that turns a prepared draft into the tracker's next value.
//
// The original is `src/delta/tracker.ts` (2,319 lines). A tracker holds one JSON value and a revision.
// `begin_change` hands out a draft: a copy-on-write overlay that records writes without touching the
// base, so the tracked value keeps being readable and a change that is never adopted costs nothing.
// `prepare` freezes the draft, emits the ops that carry it and materializes its value; `adopt` is the
// infallible pointer swap that makes it the tracked value and bumps the revision.
//
// The original implements the draft as a `Proxy` per container, with the overlay state smuggled into a
// symbol-keyed slot on the proxy target. Rust has no proxy, so a draft here is an explicit overlay tree:
// one node per container a write reached, keyed by the parent node and the segment it came through.
// Every mutation the original performs through `draft.list.push(x)` is a method here, and every write is
// the same write the proxy trap would have made: a single write slot, a map of further writes, a deletion
// slot, the append log, and an array's piece list (`pieces.rs`).
//
// The op shapes are the original's exactly, because a replica applies them and compares nothing else:
// `s`/`d`/`a`/`t` per object key, `p`/`m` for an array's structure, `r` only for a replacement.
//
// Deliberate divergences, each because the port's strings are code points where JavaScript's are code
// units, or because a proxy's identity tricks have no Rust equivalent:
//
// * Text: a slice always keeps whole code points. JavaScript's `String.prototype.slice` can hand back
//   half a surrogate pair, so a writer that assigns a lone surrogate and then extends it gets two `a`
//   ops there; `data::js::slice_units` returns the whole character instead, so the port never writes an
//   unpaired surrogate and such a pair of writes lands as one append of the combined tail or a set. A
//   trim count is still counted in code units, as the original counts it, and `op.rs`'s applier lands on
//   whole code points the same way.
// * A container is compared by pointer where the original compares by `===`: `dpi_schema::Value` is
//   immutable and `Rc`-shared, so a clone that shares its nodes is the same value, and a rebuilt one is
//   a different value, exactly as `===` decides in JavaScript.
// * Writes *through* an object key the same change assigned (the original's "placement") are refused with
//   `TrackerError::Placement`. The original has a proxy standing in for the assigned object, so it folds
//   the later write into the assignment's set op; a Rust draft has nothing to stand in with, so it asks
//   the caller to assign the finished container. Array elements are different: an element's node exists
//   as soon as the element does, so writing through one, and writing through one whose index a splice
//   moved, both work and both land in the oracle.
// * An element this change *inserted* carries its writes in the insert op rather than as sets after it,
//   which is what the original's placement fold produces too.
//
// Not ported at all: the dense-region batching (an optimisation that folds 256 neighbouring element
// writes into one `p`), the reserved-key fold (`__proto__` and friends become one set at the ancestor),
// `sort`/`reverse`/`copyWithin`/`fill` beyond what `pieces.rs` supports, and the replacement-noop check
// against a tracker's current value when the tracker has moved on.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::data::js::{code_units, slice_units};
use crate::data::plain_json::same_json;
use crate::delta::op::{Op, Path, Seg};
use crate::delta::pieces::{self, FORWARD, Piece, PieceKind};

/// Where a draft's context is in its life: the original's `Status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusKind {
    /// Writable, not yet prepared.
    Open,
    /// Frozen, ops emitted, waiting for `adopt`.
    Prepared,
    /// Adopted by its tracker.
    Consumed,
    /// Abandoned; the draft is dead.
    Aborted,
    /// A competing change was adopted first.
    Stale,
}

type Status = Rc<Cell<StatusKind>>;

/// Why a tracker or draft operation is refused.
///
/// The original reports these as `TypeError`/`Error` messages; the code is the message's identity and
/// [`std::fmt::Display`] keeps the original's words, so a test can compare either.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackerError {
    /// The path does not resolve: a missing parent, a scalar where a container is needed, an index past
    /// the end, or a write that would leave an array hole.
    Path(Path),
    /// A write below a container the same change assigned: its ops would not carry the write.
    Placement(Path),
    /// `append_text` needs an existing string at the path.
    NotText(Path),
    /// The prepared change belongs to a different tracker.
    WrongOwner,
    /// The prepared change was already adopted.
    AlreadyUsed,
    /// The prepared change was aborted.
    Aborted,
    /// The prepared change is stale: its base is no longer the tracked value.
    Stale,
    /// The prepared change was never prepared.
    NotReady,
    /// The draft is settled: prepared, aborted, or made stale by another change being adopted.
    Settled,
}

impl TrackerError {
    /// The identity of the refusal, as the fixture records it.
    pub fn code(&self) -> &'static str {
        match self {
            TrackerError::Path(_) => "path",
            TrackerError::Placement(_) => "placement",
            TrackerError::NotText(_) => "notText",
            TrackerError::WrongOwner => "wrongOwner",
            TrackerError::AlreadyUsed => "alreadyUsed",
            TrackerError::Aborted => "aborted",
            TrackerError::Stale => "stale",
            TrackerError::NotReady => "notReady",
            TrackerError::Settled => "settled",
        }
    }
}

fn show_path(path: &[Seg]) -> String {
    dpi_schema::json::stringify(&JsonValue::array(
        path.iter().map(Seg::to_json).collect::<Vec<_>>(),
    ))
}

impl std::fmt::Display for TrackerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrackerError::Path(path) => {
                write!(formatter, "Path does not resolve: {}", show_path(path))
            }
            TrackerError::Placement(path) => {
                write!(
                    formatter,
                    "Write below an assigned container: {}",
                    show_path(path)
                )
            }
            TrackerError::NotText(path) => {
                write!(
                    formatter,
                    "appendText() needs a string at {}",
                    show_path(path)
                )
            }
            TrackerError::WrongOwner => {
                formatter.write_str("Prepared change belongs to a different tracker")
            }
            TrackerError::AlreadyUsed => {
                formatter.write_str("Prepared change has already been used")
            }
            TrackerError::Aborted => formatter.write_str("Prepared change has been aborted"),
            TrackerError::Stale => formatter.write_str("Prepared change is stale"),
            TrackerError::NotReady => formatter.write_str("Prepared change is not ready"),
            TrackerError::Settled => formatter.write_str("Cannot use a settled overlay"),
        }
    }
}

impl std::error::Error for TrackerError {}

/// The drafts a tracker still holds unsettled, which an adoption makes stale.
///
/// Shared with each [`Change`] so a change can register and settle itself without holding the tracker
/// borrowed: the original keeps the same two fields on the tracker, with weak references in place of a
/// list a Rust drop removes from.
#[derive(Default)]
struct Registry {
    /// The most recent open draft, which a later `begin_change` demotes.
    open: Option<Status>,
    /// Earlier drafts still open; adopting any change makes them all stale.
    competitors: Vec<Status>,
}

/// A tracked value, its revision, and the drafts opened over it.
pub struct Tracker {
    owner: Rc<()>,
    value: JsonValue,
    revision: u64,
    registry: Rc<RefCell<Registry>>,
}

impl Tracker {
    /// Takes ownership of a value at revision 0.
    pub fn track(initial: JsonValue) -> Tracker {
        Tracker {
            owner: Rc::new(()),
            value: initial,
            revision: 0,
            registry: Rc::new(RefCell::new(Registry::default())),
        }
    }

    /// The tracked value. Its containers are shared, so this is free.
    pub fn value(&self) -> &JsonValue {
        &self.value
    }

    /// How many changes have been adopted.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Opens a draft. A draft still open becomes a competitor: adopting anything makes it stale.
    pub fn begin_change(&mut self) -> Change {
        let status: Status = Rc::new(Cell::new(StatusKind::Open));
        {
            let mut registry = self.registry.borrow_mut();
            if let Some(open) = registry.open.take() {
                registry.competitors.push(open);
            }
            registry.open = Some(status.clone());
        }
        Change {
            owner: self.owner.clone(),
            registry: self.registry.clone(),
            draft: Draft {
                status,
                released: false,
                base: self.value.clone(),
                base_revision: self.revision,
                nodes: vec![Node::new(
                    None,
                    ChildKey::Key(String::new()),
                    self.value.clone(),
                )],
                dirty: Vec::new(),
            },
            settled: false,
        }
    }

    /// Prepares a whole-value replacement: one `r` op, or none when the value is unchanged.
    pub fn prepare_replace(&mut self, value: JsonValue) -> Prepared {
        let status: Status = Rc::new(Cell::new(StatusKind::Prepared));
        let ops = if same_json(&self.value, &value, None) {
            Vec::new()
        } else {
            vec![Op::Replace(value.clone())]
        };
        Prepared {
            owner: self.owner.clone(),
            base: self.value.clone(),
            value,
            ops,
            base_revision: self.revision,
            status,
        }
    }

    /// Makes a prepared change the tracked value. The only failure modes are a prepared change that is
    /// no longer usable: another tracker's, already adopted, aborted, or prepared from an older revision.
    pub fn adopt(&mut self, prepared: &Prepared) -> Result<(), TrackerError> {
        if !Rc::ptr_eq(&prepared.owner, &self.owner) {
            return Err(TrackerError::WrongOwner);
        }
        match prepared.status.get() {
            StatusKind::Consumed => return Err(TrackerError::AlreadyUsed),
            StatusKind::Aborted => return Err(TrackerError::Aborted),
            StatusKind::Stale => return Err(TrackerError::Stale),
            StatusKind::Prepared => {}
            StatusKind::Open => return Err(TrackerError::NotReady),
        }
        if prepared.base_revision != self.revision {
            prepared.status.set(StatusKind::Stale);
            return Err(TrackerError::Stale);
        }
        self.value = prepared.value.clone();
        prepared.status.set(StatusKind::Consumed);
        self.revision += 1;
        self.invalidate();
        Ok(())
    }

    /// Marks every draft this tracker still holds stale: one of them won.
    fn invalidate(&mut self) {
        let mut registry = self.registry.borrow_mut();
        for status in registry
            .open
            .take()
            .into_iter()
            .chain(registry.competitors.drain(..))
        {
            if status.get() == StatusKind::Open || status.get() == StatusKind::Prepared {
                status.set(StatusKind::Stale);
            }
        }
    }
}

/// One change in progress: the draft, and the tracker registry it settles into.
///
/// `draft()` refuses once the change is settled, the way the original's `state` getter throws after
/// `prepare()` released the context.
pub struct Change {
    owner: Rc<()>,
    registry: Rc<RefCell<Registry>>,
    draft: Draft,
    settled: bool,
}

impl Change {
    /// The draft to write through. Its writes refuse with `Settled` once the change is settled, as the
    /// original's overlay does.
    pub fn draft(&mut self) -> &mut Draft {
        &mut self.draft
    }

    /// Freezes the draft, emits its ops and materializes its value. A second call is `Settled`.
    pub fn prepare(&mut self) -> Result<Prepared, TrackerError> {
        if self.settled {
            return Err(TrackerError::Settled);
        }
        self.draft.assert_writable()?;
        let ops = self.draft.emit_ops();
        let value = if ops.is_empty() {
            self.draft.base.clone()
        } else {
            self.draft.materialize_root()
        };
        self.draft.status.set(StatusKind::Prepared);
        self.draft.released = true;
        self.settled = true;
        // The original releases the context here, so a later adoption does not walk this draft.
        self.release();
        Ok(Prepared {
            owner: self.owner.clone(),
            base: self.draft.base.clone(),
            value,
            ops,
            base_revision: self.draft.base_revision,
            status: self.draft.status.clone(),
        })
    }

    /// Discards the draft. Its writes never reach the tracker.
    pub fn abort(&mut self) {
        if self.settled {
            return;
        }
        self.draft.status.set(StatusKind::Aborted);
        self.draft.released = true;
        self.settled = true;
        self.release();
    }

    fn release(&mut self) {
        let mut registry = self.registry.borrow_mut();
        if let Some(open) = &registry.open {
            if Rc::ptr_eq(open, &self.draft.status) {
                registry.open = None;
                return;
            }
        }
        registry
            .competitors
            .retain(|entry| !Rc::ptr_eq(entry, &self.draft.status));
    }
}

impl Drop for Change {
    fn drop(&mut self) {
        if !self.settled {
            self.release();
        }
    }
}

/// A prepared change: its ops, its value, and the base it was prepared from.
pub struct Prepared {
    owner: Rc<()>,
    base: JsonValue,
    value: JsonValue,
    ops: Vec<Op>,
    base_revision: u64,
    status: Status,
}

impl Prepared {
    /// The ops the change emits, in order.
    pub fn ops(&self) -> &[Op] {
        &self.ops
    }

    /// The value the change produces.
    pub fn value(&self) -> &JsonValue {
        &self.value
    }

    /// The tracked value the change was prepared from.
    pub fn base(&self) -> &JsonValue {
        &self.base
    }

    /// The revision the change was prepared against.
    pub fn base_revision(&self) -> u64 {
        self.base_revision
    }

    /// Discards the change: adopting it afterwards is `Aborted`.
    pub fn abort(&mut self) {
        if self.status.get() == StatusKind::Prepared {
            self.status.set(StatusKind::Aborted);
        }
    }

    /// The ops as the original's tuples, for a caller that records them.
    pub fn ops_json(&self) -> JsonValue {
        JsonValue::array(self.ops.iter().map(Op::to_json).collect::<Vec<_>>())
    }
}

/// What a node was reached through: an object key, or an array element from the base array or from one
/// of the overlay's insert sources.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ChildKey {
    /// An object key.
    Key(String),
    /// The base array's element at this source index.
    Base(i64),
    /// The `source`-th insert's element at this source index.
    Insert { source: usize, index: i64 },
}

impl ChildKey {
    fn is_same_key(&self, other: &ChildKey) -> bool {
        match (self, other) {
            (ChildKey::Key(left), ChildKey::Key(right)) => left == right,
            (ChildKey::Base(left), ChildKey::Base(right)) => left == right,
            (
                ChildKey::Insert {
                    source: left_source,
                    index: left_index,
                },
                ChildKey::Insert {
                    source: right_source,
                    index: right_index,
                },
            ) => left_source == right_source && left_index == right_index,
            _ => false,
        }
    }
}

/// One container the draft got to: the base container it shadows and the writes recorded against it.
struct Node {
    parent: Option<usize>,
    key: ChildKey,
    /// The container this node shadows. Compared by pointer wherever the original compares by `===`.
    base: JsonValue,
    dirty: bool,
    /// Written keys, in the order they were first written; `values` runs parallel to it.
    keys: Vec<String>,
    values: Vec<JsonValue>,
    /// Keys deleted in this change, in order.
    deletes: Vec<String>,
    /// Keys this change deleted and then wrote again: emitted as a delete and a set, and ordered last.
    readded: Vec<String>,
    /// Appended text per key: the `a` op, and the reason an append costs no string comparison.
    appends: Vec<(String, String)>,
    /// The array overlay, for an array node.
    array: Option<Overlay>,
    /// Child nodes by the key they were reached through.
    children: Vec<(ChildKey, usize)>,
}

impl Node {
    fn new(parent: Option<usize>, key: ChildKey, base: JsonValue) -> Node {
        let array = match &base {
            JsonValue::Array(items) => Some(Overlay::new(items.len())),
            _ => None,
        };
        Node {
            parent,
            key,
            base,
            dirty: false,
            keys: Vec::new(),
            values: Vec::new(),
            deletes: Vec::new(),
            readded: Vec::new(),
            appends: Vec::new(),
            array,
            children: Vec::new(),
        }
    }

    /// The base's own entries, or its elements.
    fn base_get(&self, key: &str) -> Option<&JsonValue> {
        self.base.get(key)
    }

    fn base_has(&self, key: &str) -> bool {
        self.base.get(key).is_some()
    }

    fn write_position(&self, key: &str) -> Option<usize> {
        self.keys.iter().position(|candidate| candidate == key)
    }

    fn has_write(&self, key: &str) -> bool {
        self.write_position(key).is_some()
    }

    /// The value a write gave the key.
    fn write_value(&self, key: &str) -> Option<&JsonValue> {
        self.write_position(key).map(|at| &self.values[at])
    }

    fn deleted(&self, key: &str) -> bool {
        self.deletes.iter().any(|candidate| candidate == key)
    }

    /// Whether the draft's object has the key: a write, or the base's own key, unless deleted.
    fn object_has(&self, key: &str) -> bool {
        if self.deleted(key) {
            return false;
        }
        self.has_write(key) || self.base_has(key)
    }

    /// The draft's value for the key.
    fn object_value(&self, key: &str) -> Option<&JsonValue> {
        match self.write_value(key) {
            Some(value) => Some(value),
            None => self.base_get(key),
        }
    }
}

/// The array overlay a node carries: its piece list, its insert sources, and the element overrides.
struct Overlay {
    pieces: Vec<Piece>,
    sources: Vec<Vec<JsonValue>>,
    base_overrides: Vec<(i64, JsonValue)>,
    insert_overrides: Vec<(usize, Vec<(i64, JsonValue)>)>,
    structural: bool,
}

impl Overlay {
    fn new(base_length: usize) -> Overlay {
        let pieces = if base_length == 0 {
            Vec::new()
        } else {
            vec![Piece {
                kind: PieceKind::Base,
                start: 0,
                length: base_length as i64,
                step: FORWARD,
            }]
        };
        Overlay {
            pieces,
            sources: Vec::new(),
            base_overrides: Vec::new(),
            insert_overrides: Vec::new(),
            structural: false,
        }
    }

    fn length(&self) -> i64 {
        pieces::length(&self.pieces)
    }

    /// The element at a logical index, as the draft sees it.
    fn entry(&self, base: &JsonValue, index: i64) -> Option<JsonValue> {
        let (position, offset) = pieces::locate(&self.pieces, index)?;
        let piece = self.pieces[position];
        let source = piece.start + piece.step * offset;
        Some(self.entry_at(base, piece, source))
    }

    /// The element a piece reads at one of its source indexes, with overrides applied.
    fn entry_at(&self, base: &JsonValue, piece: Piece, source: i64) -> JsonValue {
        match piece.kind {
            PieceKind::Base => {
                if let Some((_, value)) = self
                    .base_overrides
                    .iter()
                    .find(|(index, _)| *index == source)
                {
                    return value.clone();
                }
                base.items()[source as usize].clone()
            }
            PieceKind::Insert(insertion) => {
                if let Some((_, overrides)) = self
                    .insert_overrides
                    .iter()
                    .find(|(key, _)| *key == insertion)
                {
                    if let Some((_, value)) = overrides.iter().find(|(index, _)| *index == source) {
                        return value.clone();
                    }
                }
                self.sources[insertion][source as usize].clone()
            }
        }
    }

    /// A write that replaced one source element, if this change made one.
    fn override_at(&self, piece: Piece, source: i64) -> Option<&JsonValue> {
        match piece.kind {
            PieceKind::Base => self
                .base_overrides
                .iter()
                .find(|(index, _)| *index == source)
                .map(|(_, value)| value),
            PieceKind::Insert(insertion) => self
                .insert_overrides
                .iter()
                .find(|(key, _)| *key == insertion)
                .and_then(|(_, overrides)| overrides.iter().find(|(index, _)| *index == source))
                .map(|(_, value)| value),
        }
    }

    /// The logical index of one element of the base array, or `None` when it was removed.
    fn base_logical(&self, source: i64) -> Option<i64> {
        if !self.structural {
            return Some(source);
        }
        logical_position(&self.pieces, &ChildKey::Base(source))
    }

    /// The logical index of one element of an insert, or `None` when it was removed.
    fn insert_logical(&self, source: usize, index: i64) -> Option<i64> {
        logical_position(&self.pieces, &ChildKey::Insert { source, index })
    }
}

/// The logical index of a piece's element in the piece list.
fn logical_position(pieces: &[Piece], key: &ChildKey) -> Option<i64> {
    let mut logical = 0;
    for piece in pieces {
        let holds = match (piece.kind, key) {
            (PieceKind::Base, &ChildKey::Base(source)) => piece_holds(piece, source),
            (PieceKind::Insert(insertion), &ChildKey::Insert { source, index }) => {
                insertion == source && piece_holds(piece, index)
            }
            _ => false,
        };
        if holds {
            let offset = match *key {
                ChildKey::Base(source) => (source - piece.start) * piece.step,
                ChildKey::Insert { index, .. } => (index - piece.start) * piece.step,
                ChildKey::Key(_) => 0,
            };
            return Some(logical + offset);
        }
        logical += piece.length;
    }
    None
}

fn piece_holds(piece: &Piece, source: i64) -> bool {
    let offset = (source - piece.start) * piece.step;
    offset >= 0 && offset < piece.length
}

/// Whether two values are the same container, which is JavaScript's `===` for the two objects a tracker
/// hands out: `dpi_schema::Value` shares its containers by `Rc`, so the pointer decides.
fn same_container(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Array(left), JsonValue::Array(right)) => Rc::ptr_eq(left, right),
        (JsonValue::Object(left), JsonValue::Object(right)) => Rc::ptr_eq(left, right),
        _ => false,
    }
}

/// Whether a value is an object or an array: the values the original calls containers.
fn is_container(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Array(_) | JsonValue::Object(_))
}

/// A draft: the overlay tree, and the base it is written over.
pub struct Draft {
    status: Status,
    /// Set once the change settled: the overlay is gone and every access is refused as settled.
    released: bool,
    base: JsonValue,
    base_revision: u64,
    nodes: Vec<Node>,
    /// Nodes marked dirty, in marking order.
    dirty: Vec<usize>,
}

impl Draft {
    /// The base value the draft was opened over.
    pub fn base(&self) -> &JsonValue {
        &self.base
    }

    /// Whether this draft may still be read.
    fn assert_readable(&self) -> Result<(), TrackerError> {
        match self.status.get() {
            StatusKind::Open | StatusKind::Prepared if !self.released => Ok(()),
            _ => Err(TrackerError::Settled),
        }
    }

    /// Whether this draft may still be written: only while it is open and its change is unsettled.
    fn assert_writable(&self) -> Result<(), TrackerError> {
        match self.status.get() {
            StatusKind::Open if !self.released => Ok(()),
            _ => Err(TrackerError::Settled),
        }
    }

    /// Writes `value` at `path`. An array index one past the end appends; nothing else creates a hole.
    pub fn set(&mut self, path: &[Seg], value: JsonValue) -> Result<(), TrackerError> {
        self.assert_writable()?;
        let Some((last, parents)) = path.split_last() else {
            return Err(TrackerError::Path(Vec::new()));
        };
        let node = self.descend(parents, path)?;
        match last {
            Seg::Key(key) => {
                self.nodes[node]
                    .appends
                    .retain(|(candidate, _)| candidate != key);
                self.set_object_write(node, key, value);
                Ok(())
            }
            Seg::Index(index) => self.set_array_index(node, *index as i64, value, path),
        }
    }

    /// Deletes the object key at `path`. Deleting an array element is refused: an array cannot hold a
    /// hole, and the original refuses it too.
    pub fn delete(&mut self, path: &[Seg]) -> Result<(), TrackerError> {
        self.assert_writable()?;
        let Some((last, parents)) = path.split_last() else {
            return Err(TrackerError::Path(Vec::new()));
        };
        let node = self.descend(parents, path)?;
        let Seg::Key(key) = last else {
            return Err(TrackerError::Path(path.to_vec()));
        };
        if self.nodes[node].array.is_some() {
            return Err(TrackerError::Path(path.to_vec()));
        }
        let has = self.nodes[node].object_has(key);
        if !has {
            return Ok(());
        }
        self.delete_object_write(node, key);
        Ok(())
    }

    /// Appends `text` to the string at `path`, recording one `a` op rather than comparing strings.
    pub fn append_text(&mut self, path: &[Seg], text: &str) -> Result<(), TrackerError> {
        self.assert_writable()?;
        let Some((last, parents)) = path.split_last() else {
            return Err(TrackerError::Path(Vec::new()));
        };
        let node = self.descend(parents, path)?;
        let Seg::Key(key) = last else {
            return Err(TrackerError::NotText(path.to_vec()));
        };
        if self.nodes[node].array.is_some() {
            return Err(TrackerError::NotText(path.to_vec()));
        }
        let Some(JsonValue::String(current)) = self.nodes[node].object_value(key).cloned() else {
            return Err(TrackerError::NotText(path.to_vec()));
        };
        if text.is_empty() {
            return Ok(());
        }
        // A key that already has an append keeps it; a key the change already wrote keeps no append (the
        // set carries the text); a key only the base has starts an append log, so the op is one `a`.
        let appended = match self.nodes[node]
            .appends
            .iter()
            .find(|(candidate, _)| candidate == key)
        {
            Some((_, text)) => Some(text.clone()),
            None if self.nodes[node].has_write(key) => None,
            None => Some(String::new()),
        };
        let combined = format!("{current}{text}");
        self.set_object_write(node, key, JsonValue::string(combined));
        if let Some(appended) = appended {
            let combined = format!("{appended}{text}");
            match self.nodes[node]
                .appends
                .iter_mut()
                .find(|(candidate, _)| candidate == key)
            {
                Some((_, existing)) => *existing = combined,
                None => self.nodes[node].appends.push((key.clone(), combined)),
            }
        }
        Ok(())
    }

    /// Splices the array at `path`: `delete` elements from `start`, `items` in their place.
    ///
    /// `start` and `delete` carry `Array.prototype.splice`'s clamping: a negative start counts from the
    /// end, and a delete count is clamped to what is there.
    pub fn splice(
        &mut self,
        path: &[Seg],
        start: i64,
        delete: i64,
        items: Vec<JsonValue>,
    ) -> Result<(), TrackerError> {
        self.assert_writable()?;
        let node = self.descend(path, path)?;
        if self.nodes[node].array.is_none() {
            return Err(TrackerError::Path(path.to_vec()));
        }
        let length = self.nodes[node].array.as_ref().expect("array").length();
        let start = clamp_index(start, length);
        let remove = delete.max(0).min(length - start);
        let inserted = self.insert_piece(node, items);
        self.replace_range(node, start, remove, inserted);
        Ok(())
    }

    /// Appends `values` to the array at `path`.
    pub fn push(&mut self, path: &[Seg], values: Vec<JsonValue>) -> Result<(), TrackerError> {
        self.assert_writable()?;
        let node = self.descend(path, path)?;
        if self.nodes[node].array.is_none() {
            return Err(TrackerError::Path(path.to_vec()));
        }
        if values.is_empty() {
            return Ok(());
        }
        let length = self.nodes[node].array.as_ref().expect("array").length();
        let inserted = self.insert_piece(node, values);
        self.replace_range(node, length, 0, inserted);
        Ok(())
    }

    /// The value at `path` as the draft sees it: the writes applied, the base where nothing was written.
    pub fn value_at(&mut self, path: &[Seg]) -> Result<JsonValue, TrackerError> {
        self.assert_readable()?;
        let node = self.descend(path, path)?;
        Ok(self.materialize(node))
    }

    /// The draft's whole value.
    pub fn value(&self) -> JsonValue {
        self.materialize(0)
    }

    fn set_object_write(&mut self, node: usize, key: &str, value: JsonValue) {
        let entry = &mut self.nodes[node];
        let was_deleted = entry.deleted(key);
        let in_base = entry.base_has(key);
        match entry.write_position(key) {
            Some(at) => entry.values[at] = value,
            None => {
                entry.keys.push(key.to_string());
                entry.values.push(value);
            }
        }
        // A key the change deleted and wrote again is a delete and a set, emitted in that order: a replay
        // that only saw the set would keep the key's old position, and the draft's is the end.
        if was_deleted && in_base && !entry.readded.iter().any(|candidate| candidate == key) {
            entry.readded.push(key.to_string());
        }
        entry.deletes.retain(|candidate| candidate != key);
        entry.dirty = true;
        self.mark_dirty(node);
    }

    fn delete_object_write(&mut self, node: usize, key: &str) {
        let entry = &mut self.nodes[node];
        if let Some(at) = entry.write_position(key) {
            entry.keys.remove(at);
            entry.values.remove(at);
        }
        entry.readded.retain(|candidate| candidate != key);
        entry.appends.retain(|(candidate, _)| candidate != key);
        if !entry.deleted(key) {
            entry.deletes.push(key.to_string());
        }
        entry.dirty = true;
        self.mark_dirty(node);
    }

    fn mark_dirty(&mut self, node: usize) {
        if !self.nodes[node].dirty {
            self.nodes[node].dirty = true;
        }
        if !self.dirty.contains(&node) {
            self.dirty.push(node);
        }
    }

    /// An insert source holding `items`, as one piece.
    fn insert_piece(&mut self, node: usize, items: Vec<JsonValue>) -> Vec<Piece> {
        if items.is_empty() {
            return Vec::new();
        }
        let overlay = self.nodes[node].array.as_mut().expect("array");
        let source = overlay.sources.len();
        let length = items.len() as i64;
        overlay.sources.push(items);
        vec![Piece {
            kind: PieceKind::Insert(source),
            start: 0,
            length,
            step: FORWARD,
        }]
    }

    /// Splices the piece list and marks the overlay structural.
    fn replace_range(&mut self, node: usize, index: i64, remove: i64, inserted: Vec<Piece>) {
        if remove == 0 && inserted.is_empty() {
            return;
        }
        let overlay = self.nodes[node].array.as_mut().expect("array");
        pieces::replace_range(
            &mut overlay.pieces,
            &mut overlay.sources,
            index,
            remove,
            inserted,
        );
        overlay.structural = true;
        // A splice that removes and reinserts the same element leaves no structural change, but the
        // original marks the overlay structural regardless; the plan it derives is identical either way.
        self.mark_dirty(node);
    }

    fn set_array_index(
        &mut self,
        node: usize,
        index: i64,
        value: JsonValue,
        path: &[Seg],
    ) -> Result<(), TrackerError> {
        if self.nodes[node].array.is_none() {
            return Err(TrackerError::Path(path.to_vec()));
        }
        let length = self.nodes[node].array.as_ref().expect("array").length();
        if index > length {
            return Err(TrackerError::Path(path.to_vec()));
        }
        if index == length {
            let inserted = self.insert_piece(node, vec![value]);
            self.replace_range(node, length, 0, inserted);
            return Ok(());
        }
        let overlay = self.nodes[node].array.as_ref().expect("array");
        let (position, offset) = pieces::locate(&overlay.pieces, index)
            .ok_or_else(|| TrackerError::Path(path.to_vec()))?;
        let piece = overlay.pieces[position];
        let source = piece.start + piece.step * offset;
        let current = overlay.entry_at(&self.nodes[node].base, piece, source);
        if !is_container(&value) && same_json(&current, &value, None) {
            return Ok(());
        }
        let base_value = self.nodes[node].base.items()[source as usize].clone();
        let overlay = self.nodes[node].array.as_mut().expect("array");
        match piece.kind {
            PieceKind::Base => {
                if !is_container(&value) && same_json(&base_value, &value, None) {
                    overlay.base_overrides.retain(|(at, _)| *at != source);
                } else {
                    match overlay
                        .base_overrides
                        .iter_mut()
                        .find(|(at, _)| *at == source)
                    {
                        Some((_, existing)) => *existing = value,
                        None => overlay.base_overrides.push((source, value)),
                    }
                }
            }
            PieceKind::Insert(insertion) => {
                let original = overlay.sources[insertion][source as usize].clone();
                let position = overlay
                    .insert_overrides
                    .iter()
                    .position(|(at, _)| *at == insertion);
                if !is_container(&value) && same_json(&original, &value, None) {
                    if let Some(position) = position {
                        let overrides = &mut overlay.insert_overrides[position].1;
                        overrides.retain(|(at, _)| *at != source);
                        if overrides.is_empty() {
                            overlay.insert_overrides.remove(position);
                        }
                    }
                } else {
                    let position = match position {
                        Some(position) => position,
                        None => {
                            overlay.insert_overrides.push((insertion, Vec::new()));
                            overlay.insert_overrides.len() - 1
                        }
                    };
                    let overrides = &mut overlay.insert_overrides[position].1;
                    match overrides.iter_mut().find(|(at, _)| *at == source) {
                        Some((_, existing)) => *existing = value,
                        None => overrides.push((source, value)),
                    }
                }
            }
        }
        self.mark_dirty(node);
        Ok(())
    }

    /// Walks `segments` from the root, creating a node for each container it reaches.
    fn descend(&mut self, segments: &[Seg], full: &[Seg]) -> Result<usize, TrackerError> {
        let mut node = 0;
        for (position, segment) in segments.iter().enumerate() {
            node = self.descend_one(node, segment, &full[..=position])?;
        }
        Ok(node)
    }

    fn descend_one(
        &mut self,
        parent: usize,
        segment: &Seg,
        path: &[Seg],
    ) -> Result<usize, TrackerError> {
        // The key and the container it holds, read in one step: an array child's piece has to be read at
        // its source index, which is not the logical index the path names.
        let (key, value) = match (&self.nodes[parent].array, segment) {
            (None, Seg::Key(name)) => {
                if self.nodes[parent].has_write(name) {
                    return Err(TrackerError::Placement(path.to_vec()));
                }
                let value = self.nodes[parent]
                    .base_get(name)
                    .cloned()
                    .ok_or_else(|| TrackerError::Path(path.to_vec()))?;
                (ChildKey::Key(name.clone()), value)
            }
            (Some(overlay), Seg::Index(index)) => {
                let (position, offset) = pieces::locate(&overlay.pieces, *index as i64)
                    .ok_or_else(|| TrackerError::Path(path.to_vec()))?;
                let piece = overlay.pieces[position];
                let source = piece.start + piece.step * offset;
                let key = match piece.kind {
                    PieceKind::Base => ChildKey::Base(source),
                    PieceKind::Insert(insertion) => ChildKey::Insert {
                        source: insertion,
                        index: source,
                    },
                };
                // An element this change assigned is a placement: a write below it would be lost, so the
                // port asks the caller to assign the finished element instead (see the module header).
                if overlay.override_at(piece, source).is_some() {
                    return Err(TrackerError::Placement(path.to_vec()));
                }
                let value = overlay.entry_at(&self.nodes[parent].base, piece, source);
                (key, value)
            }
            _ => return Err(TrackerError::Path(path.to_vec())),
        };
        if let Some((_, child)) = self.nodes[parent]
            .children
            .iter()
            .find(|(candidate, _)| candidate.is_same_key(&key))
        {
            return Ok(*child);
        }
        if !is_container(&value) {
            return Err(TrackerError::Path(path.to_vec()));
        }
        let index = self.nodes.len();
        self.nodes.push(Node::new(Some(parent), key.clone(), value));
        self.nodes[parent].children.push((key, index));
        Ok(index)
    }

    /// Whether the node sits below an element the same change inserted or assigned: its writes are part of
    /// the enclosing structural op, not ops of their own.
    fn is_placed(&self, index: usize) -> bool {
        let mut current = index;
        while let Some(parent) = self.nodes[current].parent {
            if matches!(self.nodes[current].key, ChildKey::Insert { .. }) {
                return true;
            }
            current = parent;
        }
        false
    }

    /// The node's path, or `None` when the parent no longer holds the container the node shadows.
    fn path_of(&self, index: usize) -> Option<Path> {
        let mut segments: Vec<Seg> = Vec::new();
        let mut current = index;
        while let (Some(parent), key) =
            (self.nodes[current].parent, self.nodes[current].key.clone())
        {
            let entry = &self.nodes[current];
            let segment = match (&self.nodes[parent].array, &key) {
                (None, ChildKey::Key(name)) => {
                    let parent_node = &self.nodes[parent];
                    let value = parent_node.object_value(name)?;
                    if !same_container(value, &entry.base) {
                        return None;
                    }
                    Seg::Key(name.clone())
                }
                (Some(overlay), _) => {
                    let logical = match key {
                        ChildKey::Base(source) => overlay.base_logical(source),
                        ChildKey::Insert { source, index } => overlay.insert_logical(source, index),
                        ChildKey::Key(_) => None,
                    }?;
                    let parent_node = &self.nodes[parent];
                    let current = overlay.entry(&parent_node.base, logical)?;
                    if !same_container(&current, &entry.base) {
                        return None;
                    }
                    Seg::Index(logical as u64)
                }
                _ => return None,
            };
            segments.push(segment);
            current = parent;
        }
        segments.reverse();
        Some(segments)
    }

    /// Every op the draft's writes produce, in the original's order: shallower nodes first, and within a
    /// node the append/write/delete order of `emitObjectOperations` and `emitArrayOperations`.
    fn emit_ops(&self) -> Vec<Op> {
        let mut entries: Vec<(Path, usize)> = Vec::new();
        for &node in &self.dirty {
            // A write below an inserted element is carried by the insert op that creates the element, so
            // emitting a set for it too would apply the write twice. The original calls this a placement.
            if self.is_placed(node) {
                continue;
            }
            if let Some(path) = self.path_of(node) {
                entries.push((path, node));
            }
        }
        // Stable, so two nodes at the same depth keep the order they were written in.
        entries.sort_by_key(|(path, _)| path.len());
        let mut ops = Vec::new();
        for (path, node) in entries {
            if self.nodes[node].array.is_some() {
                self.emit_array(node, &path, &mut ops);
            } else {
                self.emit_object(node, &path, &mut ops);
            }
        }
        ops
    }

    fn emit_object(&self, index: usize, path: &[Seg], ops: &mut Vec<Op>) {
        let node = &self.nodes[index];
        for key in &node.readded {
            if node.base_has(key) {
                ops.push(Op::Delete(extend(path, Seg::Key(key.clone()))));
            }
        }
        for at in 0..node.keys.len() {
            let key = node.keys[at].clone();
            let value = node.values[at].clone();
            self.emit_object_write(node, path, ops, &key, &value);
        }
        for key in &node.deletes {
            if node.base_has(key) {
                ops.push(Op::Delete(extend(path, Seg::Key(key.clone()))));
            }
        }
    }

    fn emit_object_write(
        &self,
        node: &Node,
        path: &[Seg],
        ops: &mut Vec<Op>,
        key: &str,
        value: &JsonValue,
    ) {
        let next = extend(path, Seg::Key(key.to_string()));
        if let Some((_, appended)) = node.appends.iter().find(|(candidate, _)| candidate == key) {
            ops.push(Op::Append(next, appended.clone()));
            return;
        }
        let before = if node.readded.iter().any(|candidate| candidate == key) || !node.base_has(key)
        {
            None
        } else {
            node.base_get(key)
        };
        emit_changed_value(ops, next, before, value);
    }

    fn emit_array(&self, index: usize, path: &[Seg], ops: &mut Vec<Op>) {
        let node = &self.nodes[index];
        let overlay = node.array.as_ref().expect("array");
        if overlay.structural {
            let plan = pieces::plan(node.base.items().len() as i64, &overlay.pieces);
            for (start, length) in &plan.remove_runs {
                ops.push(Op::Patch {
                    path: path.to_vec(),
                    index: *start as u64,
                    delete: *length as u64,
                    items: Vec::new(),
                });
            }
            if let Some(permutation) = &plan.permutation {
                ops.push(Op::Move {
                    path: path.to_vec(),
                    permutation: permutation.clone(),
                });
            }
            for (logical, first, end) in &plan.insert_runs {
                let mut items = Vec::new();
                for piece_index in *first..*end {
                    let piece = overlay.pieces[piece_index];
                    for offset in 0..piece.length {
                        let source = piece.start + piece.step * offset;
                        // An inserted element the change wrote through carries its write in the op, the
                        // way the original folds a placement into the insert.
                        let value = match self.child_at(index, piece, source) {
                            Some(child) => self.materialize(child),
                            None => overlay.entry_at(&node.base, piece, source),
                        };
                        items.push(value);
                    }
                }
                ops.push(Op::Patch {
                    path: path.to_vec(),
                    index: *logical as u64,
                    delete: 0,
                    items,
                });
            }
        }
        for (base_index, value) in &overlay.base_overrides {
            let Some(logical) = overlay.base_logical(*base_index) else {
                continue;
            };
            let before = &node.base.items()[*base_index as usize];
            emit_changed_value(
                ops,
                extend(path, Seg::Index(logical as u64)),
                Some(before),
                value,
            );
        }
    }

    fn materialize_root(&self) -> JsonValue {
        self.materialize(0)
    }

    /// The draft's value at one node: the base with the writes, the appends and the piece list applied.
    fn materialize(&self, index: usize) -> JsonValue {
        let node = &self.nodes[index];
        match &node.array {
            Some(overlay) => {
                let length = overlay.length();
                let mut items = Vec::with_capacity(length.max(0) as usize);
                for logical in 0..length {
                    let (position, offset) =
                        pieces::locate(&overlay.pieces, logical).expect("in range");
                    let piece = overlay.pieces[position];
                    let source = piece.start + piece.step * offset;
                    // A write through the element is recorded on its node; an assignment of the element
                    // itself is an override on the piece, and it supersedes the node: the same change
                    // writing inside an element and then replacing it keeps only the replacement, as the
                    // original's placement fold does.
                    let value = match overlay.override_at(piece, source) {
                        Some(value) => value.clone(),
                        None => match self.child_at(index, piece, source) {
                            Some(child) => self.materialize(child),
                            None => overlay.entry_at(&node.base, piece, source),
                        },
                    };
                    items.push(value);
                }
                JsonValue::array(items)
            }
            None => {
                let mut entries: Vec<(Rc<str>, JsonValue)> = Vec::new();
                let mut emitted: Vec<String> = Vec::new();
                for (key, value) in node.base.properties() {
                    let name = key.to_string();
                    if node.deleted(&name) || node.readded.iter().any(|at| at == &name) {
                        continue;
                    }
                    let value = match node.write_value(&name) {
                        Some(value) => value.clone(),
                        None => match self.child_by_key(index, &name) {
                            Some(child) => self.materialize(child),
                            None => value.clone(),
                        },
                    };
                    entries.push((key.clone(), value));
                    emitted.push(name);
                }
                for at in 0..node.keys.len() {
                    let name = node.keys[at].clone();
                    let value = node.values[at].clone();
                    match entries.iter_mut().find(|(key, _)| &**key == name.as_str()) {
                        Some((_, existing)) => *existing = value,
                        None => {
                            entries.push((Rc::from(name.as_str()), value));
                            emitted.push(name);
                        }
                    }
                }
                JsonValue::object(entries)
            }
        }
    }

    fn child_by_key(&self, node: usize, key: &str) -> Option<usize> {
        self.nodes[node]
            .children
            .iter()
            .find_map(|(entry, child)| match entry {
                ChildKey::Key(name) if name == key => Some(*child),
                _ => None,
            })
    }

    fn child_at(&self, node: usize, piece: Piece, source: i64) -> Option<usize> {
        let key = match piece.kind {
            PieceKind::Base => ChildKey::Base(source),
            PieceKind::Insert(insertion) => ChildKey::Insert {
                source: insertion,
                index: source,
            },
        };
        self.nodes[node].children.iter().find_map(|(entry, child)| {
            if entry.is_same_key(&key) {
                Some(*child)
            } else {
                None
            }
        })
    }
}

fn extend(path: &[Seg], segment: Seg) -> Path {
    let mut extended = path.to_vec();
    extended.push(segment);
    extended
}

/// `Array.prototype.splice`'s start clamp: a negative index counts from the end.
fn clamp_index(value: i64, length: i64) -> i64 {
    if value < 0 {
        (length + value).max(0)
    } else {
        value.min(length)
    }
}

/// The op for `after` at `path`, given what was there before: nothing when unchanged, an append or a
/// trim-plus-append when only the tail moved, a set otherwise.
fn emit_changed_value(
    ops: &mut Vec<Op>,
    path: Path,
    before: Option<&JsonValue>,
    after: &JsonValue,
) {
    if !is_container(after) {
        if let Some(before) = before {
            if same_json(before, after, None) {
                return;
            }
        }
    }
    if let (Some(before), true) = (before, is_container(after)) {
        if is_container(before) && same_json(before, after, None) {
            return;
        }
    }
    if let (Some(JsonValue::String(before)), JsonValue::String(after)) = (before, after) {
        let before_units = code_units(before);
        let after_units = code_units(after);
        if after_units > before_units && slice_units(after, 0, before_units) == **before {
            ops.push(Op::Append(
                path,
                slice_units(after, before_units, after_units),
            ));
            return;
        }
        let shared = overlap(before, after, 65_536, 64, 8);
        if shared > 0 {
            ops.push(Op::Trim(path.clone(), (before_units - shared) as u64));
            if after_units > shared {
                ops.push(Op::Append(path, slice_units(after, shared, after_units)));
            }
            return;
        }
    }
    ops.push(Op::Set(path, after.clone()));
}

/// The length of the tail of `before` that is also the head of `after`, counted in code units.
///
/// The original's `overlap`: scan the last `scan` units of `before`, try a `probe`-long head of `after`
/// first and then a single unit, and give up after `max_candidates` matches so a repetitive string cannot
/// make the scan quadratic. Giving up returns 0, which emits a set: larger, never wrong.
fn overlap(before: &str, after: &str, scan: usize, probe: usize, max_candidates: usize) -> usize {
    let before: Vec<u16> = before.encode_utf16().collect();
    let after: Vec<u16> = after.encode_utf16().collect();
    if before.is_empty() || after.is_empty() || scan == 0 {
        return 0;
    }
    let tail = if before.len() > scan {
        &before[before.len() - scan..]
    } else {
        &before[..]
    };
    for head_length in [probe.min(after.len()), 1] {
        if head_length == 0 {
            break;
        }
        let head = &after[..head_length];
        let mut tried = 0;
        let mut at = 0;
        while at + head_length <= tail.len() {
            if &tail[at..at + head_length] == head {
                tried += 1;
                if tried > max_candidates {
                    break;
                }
                let length = tail.len() - at;
                if length <= after.len() && tail[at..] == after[..length] {
                    return length;
                }
            }
            at += 1;
        }
        if head_length == 1 {
            break;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> Seg {
        Seg::Key(name.to_string())
    }

    fn object(entries: Vec<(&str, JsonValue)>) -> JsonValue {
        JsonValue::object(entries)
    }

    fn text(value: &JsonValue) -> String {
        dpi_schema::json::stringify(value)
    }

    /// Opens a change, runs `write`, and returns the prepared change.
    fn commit(
        tracker: &mut Tracker,
        write: impl FnOnce(&mut Draft) -> Result<(), TrackerError>,
    ) -> Result<Prepared, TrackerError> {
        let mut change = tracker.begin_change();
        write(change.draft())?;
        change.prepare()
    }

    #[test]
    fn a_scalar_set_and_a_deep_object_set_emit_one_set_each_and_adopt_bumps_the_revision() {
        let base = object(vec![("a", object(vec![("x", JsonValue::number(1.0))]))]);
        let mut tracker = Tracker::track(base.clone());
        let prepared = commit(&mut tracker, |draft| {
            draft.set(&[key("b")], JsonValue::string("x"))?;
            draft.set(&[key("a"), key("deep")], JsonValue::Bool(true))
        })
        .expect("prepared");
        assert_eq!(
            text(&prepared.ops_json()),
            r#"[["s",["b"],"x"],["s",["a","deep"],true]]"#
        );
        assert_eq!(
            text(prepared.value()),
            r#"{"a":{"x":1,"deep":true},"b":"x"}"#
        );
        tracker.adopt(&prepared).expect("adopted");
        assert_eq!(tracker.revision(), 1);
        assert_eq!(text(tracker.value()), text(prepared.value()));
        // The base value the draft was opened over was never touched.
        assert_eq!(text(&base), r#"{"a":{"x":1}}"#);
    }

    #[test]
    fn writing_one_path_twice_in_a_change_emits_the_last_value_once() {
        let mut tracker = Tracker::track(object(Vec::new()));
        let prepared = commit(&mut tracker, |draft| {
            draft.set(&[key("a")], JsonValue::number(1.0))?;
            draft.set(&[key("a")], JsonValue::number(2.0))
        })
        .expect("prepared");
        assert_eq!(text(&prepared.ops_json()), r#"[["s",["a"],2]]"#);
    }

    #[test]
    fn an_array_splice_emits_a_removal_and_an_insert() {
        let mut tracker = Tracker::track(object(vec![(
            "list",
            JsonValue::array([
                JsonValue::string("a"),
                JsonValue::string("b"),
                JsonValue::string("c"),
            ]),
        )]));
        let prepared = commit(&mut tracker, |draft| {
            draft.splice(&[key("list")], 1, 1, vec![JsonValue::string("x")])
        })
        .expect("prepared");
        assert_eq!(
            text(&prepared.ops_json()),
            r#"[["p",["list"],1,1,[]],["p",["list"],1,0,["x"]]]"#
        );
        assert_eq!(text(prepared.value()), r#"{"list":["a","x","c"]}"#);
    }

    #[test]
    fn appending_text_emits_one_append_and_keeps_code_points_whole() {
        let mut tracker = Tracker::track(object(vec![("text", JsonValue::string("a\u{1F600}"))]));
        let prepared =
            commit(&mut tracker, |draft| draft.append_text(&[key("text")], "!")).expect("prepared");
        assert_eq!(text(&prepared.ops_json()), r#"[["a",["text"],"!"]]"#);
        assert_eq!(text(prepared.value()), "{\"text\":\"a\u{1F600}!\"}");
    }

    #[test]
    fn a_competing_draft_is_settled_once_another_change_is_adopted() {
        let mut tracker = Tracker::track(object(Vec::new()));
        let first = commit(&mut tracker, |draft| {
            draft.set(&[key("a")], JsonValue::number(1.0))
        })
        .expect("prepared");
        let mut second = tracker.begin_change();
        second
            .draft()
            .set(&[key("b")], JsonValue::number(2.0))
            .expect("set");
        tracker.adopt(&first).expect("adopt");
        // The demoted draft is stale: writing through it and preparing it both refuse, as the original's
        // `assertWritable` does with "Cannot use a settled overlay".
        assert_eq!(
            second.draft().set(&[key("c")], JsonValue::Null),
            Err(TrackerError::Settled)
        );
        // Reading a settled draft is refused too.
        assert_eq!(
            second.draft().value_at(&[key("b")]),
            Err(TrackerError::Settled)
        );
        assert_eq!(second.prepare().err(), Some(TrackerError::Settled));
        assert_eq!(tracker.revision(), 1);
    }

    #[test]
    fn a_prepared_change_is_used_once() {
        let mut tracker = Tracker::track(object(Vec::new()));
        let prepared = commit(&mut tracker, |draft| {
            draft.set(&[key("a")], JsonValue::number(1.0))
        })
        .expect("prepared");
        tracker.adopt(&prepared).expect("adopted");
        assert_eq!(tracker.revision(), 1);
        assert_eq!(text(tracker.value()), r#"{"a":1}"#);
        assert_eq!(tracker.adopt(&prepared), Err(TrackerError::AlreadyUsed));
        assert_eq!(tracker.revision(), 1);
    }

    #[test]
    fn a_change_aborted_while_open_leaves_the_tracker_alone() {
        let mut tracker = Tracker::track(object(vec![("a", JsonValue::number(1.0))]));
        let mut change = tracker.begin_change();
        change
            .draft()
            .set(&[key("a")], JsonValue::number(2.0))
            .expect("set");
        assert_eq!(text(&change.draft().value()), r#"{"a":2}"#);
        change.abort();
        assert_eq!(
            change.draft().set(&[key("a")], JsonValue::Null),
            Err(TrackerError::Settled)
        );
        assert_eq!(change.prepare().err(), Some(TrackerError::Settled));
        assert_eq!(tracker.revision(), 0);
        assert_eq!(text(tracker.value()), r#"{"a":1}"#);
    }

    #[test]
    fn append_text_needs_a_string_and_a_path_through_a_scalar_is_a_path_error() {
        let mut tracker = Tracker::track(object(vec![("a", JsonValue::number(1.0))]));
        let mut change = tracker.begin_change();
        let draft = change.draft();
        assert_eq!(
            draft.append_text(&[key("a")], "x"),
            Err(TrackerError::NotText(vec![key("a")]))
        );
        // The failing prefix is the path that does not resolve, as the original's parent resolution
        // reports it.
        assert_eq!(
            draft.set(&[key("a"), key("deep")], JsonValue::Null),
            Err(TrackerError::Path(vec![key("a")]))
        );
        assert_eq!(
            draft.set(&[key("missing"), key("deep")], JsonValue::Null),
            Err(TrackerError::Path(vec![key("missing")]))
        );
    }

    #[test]
    fn a_replacement_is_one_op_and_an_unchanged_one_is_none() {
        let mut tracker = Tracker::track(object(vec![("a", JsonValue::number(1.0))]));
        let same = tracker.prepare_replace(tracker.value().clone());
        assert!(same.ops().is_empty());
        let replaced = tracker.prepare_replace(JsonValue::array([JsonValue::number(1.0)]));
        assert_eq!(text(&replaced.ops_json()), r#"[["r",[1]]]"#);
        tracker.adopt(&replaced).expect("adopted");
        assert_eq!(text(tracker.value()), "[1]");
        // The replacement prepared at revision 0 is stale now.
        assert_eq!(tracker.adopt(&same), Err(TrackerError::Stale));
    }

    #[test]
    fn a_prepared_change_of_another_tracker_is_refused() {
        let mut first = Tracker::track(object(Vec::new()));
        let mut second = Tracker::track(object(Vec::new()));
        let prepared = commit(&mut first, |draft| {
            draft.set(&[key("a")], JsonValue::number(1.0))
        })
        .expect("prepared");
        assert_eq!(second.adopt(&prepared), Err(TrackerError::WrongOwner));
        assert_eq!(second.revision(), 0);
    }
}
