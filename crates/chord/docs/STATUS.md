# Chord port: status

Where the Rust port of `packages/chord` (70,548 TypeScript lines) stands, what is not ported yet, and
where the next session resumes. The authority for what the port must do is the original's
`packages/chord/docs/design.md` (the rules) and `docs/slices.md` (the build order); this file only
records how far the port got against them.

Measured 2026-11-27. `cargo test -p chord`: 216 tests, all passing (197 unit, 19 oracle: 17 foundation, the
1 scripted tracker replay (86 steps across 15 scripts) and the 1 scripted documents replay (53 steps
across 13 scripts, 20 recorded frames)).

## What is ported

The foundation L1 and the two shared primitives every later module builds on. Files are under
`crates/chord/src/`.

| Design | Original | Port | Tests | State |
| --- | --- | --- | --- | --- |
| §8 | `src/context` | `context.rs` | 6 | cancellation, telemetry span, carried values, `background_context` |
| §30 | `src/telemetry.ts` counters | `metrics.rs` | 4 | `chord.data.walks`, `.validations`, `.compilations`; instrument cache |
| — | `src/json.ts` | `json.rs` | 4 | copying, `as_object`, strict parsing |
| §9, §22 | `src/data/errors.ts` | `data/errors.rs` | 4 + oracle | every code and reason, wire envelopes, malformed ones refused |
| §6 | `src/data/failure.ts` | `data/failure.rs` | 8 | failure causes, `broken`, `waiting_for` |
| §4 | `src/data/principal.ts` | `data/principal.rs` | 7 | keys, wire text, caches keyed by owner |
| §5 | `src/data/params.ts` | `data/params.rs` | 4 + oracle | `check_params`, identity keys, join/split escaping |
| — | `src/data/plain-json.ts` | `data/plain_json.rs` | 4 | `same_json` without serializing |
| — | `src/data/canonical-json.ts` | `data/canonical.rs` | 6 | canonical text, refusal of non-JSON |
| — | `src/data/validator.ts` | `data/validator.rs` | 3 | compiled checks, cost counting |
| §5 | `src/contracts/schema.ts` | `contracts/schema.rs` | 4 + oracle | every builder, exact keyword emission |
| §5 | `src/contracts/snapshot.ts` | `contracts/snapshot.rs` | 8 | normal form, annotations dropped, sorted sets |
| §5 | `src/contracts/fingerprint.ts` | `contracts/fingerprint.rs` | 2 + oracle | `hash64`, fingerprint over the normal form |
| §5 | `src/contracts/contract.ts` | `contracts/contract.rs` | 5 | versions, member order, grantable retention |
| §5 | `src/contracts/declare.ts` | `contracts/declare.rs` | oracle | `local`/`remote` declarations, reserved names |
| §5 | `src/contracts/host-kind.ts` | `contracts/host_kind.rs` | 5 + oracle | kinds, addresses, `key_of` without trusting the key |
| §5 | `src/contracts/params.ts` | `contracts/params.rs` | 5 | param fields, literal unions |
| §5 | `src/contracts/message.ts` | `contracts/message.rs` | 3 | `MessageData` for denials and flag labels |
| §5, slice 15 | `src/contracts/evolve.ts` | `contracts/evolve.rs` | oracle | edits, version history |
| §5, slice 7b | `src/contracts/accepts.ts` | `contracts/accepts.rs` | 4 | version mappings, refusal of incomplete tables |
| §5 | `src/data/history.ts` | `contracts/history.rs` | — | declared names per version |
| — | `WeakMap` uses | `cache.rs` | 4 | owner-keyed cache with weak handles, eviction tested |
| — | `src/contracts/member-map.ts` | `contracts/member_map.rs` | 3 | declaration-ordered names |
| — | `src/contracts/names.ts` | `contracts/names.rs` | 3 | the declaration-name rule |
| — | `src/data/js.ts` | `data/js.rs` | 2 | UTF-16 string order |
| §11 | `src/delta/index.ts` (ops) | `delta/op.rs` | 11 | `r`/`s`/`d`/`a`/`t`/`p`/`m`, paths, `apply`, `apply_immutable` |
| §11 | `src/delta/pending.ts` | `delta/pending.rs` | 7 | leaf folding, `MAX_PENDING_OPS`, overflow to replace |
| §11 | `src/delta/pieces.rs` | `delta/pieces.rs` | 7 | the array overlay's piece list and splice plan |
| §11 | `src/delta/tracker.ts` | `delta/tracker.rs` | 10 + oracle | copy-on-write drafts, `prepare`/`adopt`, `append_text`, the ops a commit emits (see the gap list below) |
| §11 | `src/watch.ts` | `watch.rs` | 12 | `Watch`, `NativeWatch`, five ends, host-driven drain |
| §11 | `src/state/batch.ts` (subset) | `documents/batch.rs` | 2 | reentrancy flag, the addresses one commit changed |
| §9 | `src/documents/definition.ts` | `documents/definition.rs` | 8 | `define_state`, schema snapshot and fingerprint, the one `initial()` check (R8), checked `migrate`, `CommitPersistence`, checkpoint rule |
| §9 | `src/documents/fence.ts` | `documents/fence.rs` | 1 | `SealToken` |
| §9, 6a §1.2 | `src/documents/slot.ts` | `documents/slot.rs` | 3 | `SlotDefinition` (declaration checks, version fence), `SingletonSlot`, the `Slot` union |
| §9, 6a §4 | `src/documents/keyed-slot.ts` | `documents/keyed_slot.rs` | 2 + oracle | residents by key, `KeySource`, `key_of`/`resolve_key`, migration on access |
| §9 | `src/store/text.ts` (keys) | `documents/key.rs` | 2 | NUL refused, code-point order for stored keys |
| §9 | `src/documents/residency.ts` | `documents/residency.rs` | 4 | idle order, granule rule, `due_at`/`sweep` (no timer: the host drives the clock) |
| §9, 6a §11 | `src/documents/address-source.ts` + `src/state/watchable.ts` (subset) | `documents/address_source.rs` | 6 | the four frame rules, `Source`'s fan-out, `WatchHandle` |
| §9 | `src/documents/documents.ts` | `documents/documents.rs` | 6 | slots across attempts, hydration, `tx`, `fence`, `seal`, `end`, delivery, `host_slots` |
| §9 | `src/documents/transaction.ts` | `documents/transaction.rs` | 9 | drafts, prepare/adopt in one batch, retire-then-draft, discard/cut, the state machine |
| §9 | `src/documents/handles.ts` | `documents/handles.rs` | 2 | `SingletonHandle`, `KeyedHandle`, `Handle` |
| — | `src/documents` error shapes | `documents/error.rs` | 3 | a declaration mistake vs a `ChordError` |

"oracle" in the Tests column means the module has no unit tests of its own and is covered by the oracle
suite. `contracts/history.rs` is a small helper that `contract.rs`'s tests exercise through their
version history.

Plus `cache.rs` (the `WeakMap` shapes) and the oracle suite below.

### Why these and not others

The slice plan builds slices 1–15 vertically, each through every layer. A port cannot do that: it has
no plugins, no links and no Node, and every slice's first line already needs the contract layer. So the
port lands the *layers* the slices all sit on, in their dependency order, and each slice then adds its
own modules on top. This is a deviation from `docs/slices.md`'s build order and worth stating plainly:
the slice plan optimises for a real caller per API, the port optimises for a verified oracle per module.
The oracle suite is what replaces the caller as the check on correctness.

## The oracle

Three suites. `tests/chord_foundation.rs` (17 tests) runs against
`tests/fixtures/chord_foundation.json`, generated by `tools/suites/chord_foundation.mjs`, which imports
the real TypeScript (`node --conditions=source`). No expected value in it was written by hand.

Covered: contract fingerprints (two pinned vectors, every member kind, an evolve history, 16 schema
cases that must and must not change a fingerprint, params order), `hash64`, the error table, error
envelopes and the refusal of malformed ones, params checks with identity keys, address keys and their
round trip, canonical JSON, principal keys and wire text, join-key escaping.

`tests/chord_tracker.rs` (1 test) runs against `tests/fixtures/chord_tracker.json`, generated by
`tools/suites/chord_tracker.mjs`. It drives the real tracker through 15 short scripted sequences - nested
object sets, an array's insert/remove/splice (including from the root), writes through array elements that
a splice moves or removes, text appends and trims across an astral code point, append/set/delete
interleaving, the same path written twice, net-noop writes, a delete followed by a re-add, emit order
between a parent and a child container, a draft's `prepare`/`adopt`/`abort`, a competitor made stale, a
replacement, and a write through a settled draft - and records for every step the ops array verbatim, the
value it materialized, the revision after it and whether it threw. The Rust test replays each script step
by step and compares every field.

`tests/chord_documents.rs` (1 test) runs against `tests/fixtures/chord_documents.json`, generated by
`tools/suites/chord_documents.mjs`. It opens a real `Documents` (its own `Batch`, no store, label
`oracle`), declares nine definitions across 13 scripts and runs 53 scripted steps: creating and reading a
document, a transaction of several writes (object keys, a nested set, an array push, one key written
twice), a nested object write, an array splice, two documents in one transaction, a no-op transaction (no
writes, and a write back to the base), a retire then a recreate, a retire-and-draft in one transaction, a
keyed slot's writes/keys/retire/watch, an address/key round trip (and the two `invalid/args` refusals), the
declaration checks (same version with another schema, older version, flipped keyedness, a newer version
whose old handle is then `released/version`), a hydration that migrates and drops a document, and a seal
followed by an end. Every step records: the watched documents' frames (ops as text, value as text, the
`retired` flag, in delivery order), each addressed document's presence, value and tracker revision, the
commit's document and op counts, and the error's code/reason/message/kind.

All three fixtures carry values as `JSON.stringify` text rather than as JSON objects: a `serde_json`
object is a sorted map, so reading a value back from one would decide JavaScript property order by key
name, which is exactly the order the tracker's ops and a set's payload depend on.

Registered in `tools/verify-oracles.sh` as `chord_oracle`, `chord_tracker` and `chord_documents`, and the
corrupt-an-expected-value check passes for all three (`ok chord_oracle`, `ok chord_tracker`,
`ok chord_documents`). The documents fixture was also tampered by hand in two places to prove it
discriminates: changing one recorded ops array (`severalWritesOneCommit`, step 0) fails with
`severalWritesOneCommit: step 0 ("tx") differs`, and changing one recorded value (`nestedObjectWrite`,
step 1) fails with `nestedObjectWrite: step 1 ("tx") differs`; both were restored byte-identical.

Regenerate:

```sh
cd /home/malachi/pi/packages/chord
node --conditions=source /home/malachi/rust-pi/tools/suites/chord_foundation.mjs \
  > /home/malachi/rust-pi/crates/chord/tests/fixtures/chord_foundation.json
node --conditions=source /home/malachi/rust-pi/tools/suites/chord_tracker.mjs \
  > /home/malachi/rust-pi/crates/chord/tests/fixtures/chord_tracker.json
node --conditions=source /home/malachi/rust-pi/tools/suites/chord_documents.mjs \
  > /home/malachi/rust-pi/crates/chord/tests/fixtures/chord_documents.json
```

`python3 tools/check-fixtures.py` reports `ok chord_documents` (the suite exports `generate()` and is
registered in `tools/gen-golden.mjs`'s `SUITES` and `SOURCE_CONDITIONS`).

`--conditions=source` is required: `@earendil-works/pi-schema` ships TypeScript only in this checkout,
so a plain `import` fails on its missing `dist/`.

### What the oracle caught

Three real port bugs, all invisible to the unit tests:

1. `identity_key` required a principal key for a remote contract and panicked without one. The
   original only uses the principal when it is given; a local identity is the same join without it.
2. `PendingOps` overwrote its own overflow: a fold that set `Replace` was then replaced by the
   `Folding` it had been building, losing the overflow entirely.
3. `Watch` cleared its `replace` flag when it handed over a failure call, so the value after a failure
   arrived as a delta instead of a root replacement — the listener would have applied ops to a document
   it never received.

The tracker oracle caught one more, in a module the tracker depends on: `op.rs`'s `trim` counted
characters where the original counts code units, so a `t` count of 3 against `"a\u{1F600}b"` dropped the
astral character where JavaScript keeps `"b"`. A second real bug was the tracker's own: a key deleted and
then written again in one change emitted only the set, which a replay would apply at the key's old position
while the draft's value put it last; the original emits a `d` and an `s`. Both are fixed and both are in the
fixture now.

Two more came from unit tests that had never been compiled (`delta` and `watch` were not declared in
`lib.rs` until this session). Both were wrong *tests*, not wrong code, and both were checked against
the real TypeScript before being corrected:

- A deep set through a scalar is a `Path` error: the original resolves the parent first, so a set can
  neither turn a scalar into an object nor create an intermediate one.
- An array index more than one past the end is `Unsafe`, not `Path`: `assertIndexInRange` runs before
  the element is read.

Lesson for the next module: declare it in `lib.rs` in the same edit that adds it, or its tests never
run and its bugs stay hidden.

The documents oracle caught three in this module, none of which the unit tests could see:

1. A migration's frame. The first cut changed a singleton's value on `hydrate` without asking its address
   source for a frame, so a watched document migrated silently. The original's `SingletonSlot.hydrate`
   calls `batch.commit(() => this.replaced())`; the port now calls `replaced` and delivers, and the
   fixture's `hydrateMigrates` script shows `[["r", {"count":0}]]` where the port sent nothing.
2. A keyed key's text rules applied at the wrong place. `KeyedSlot.key_of` refused a NUL key with
   `invalid/args`, but the original's `keyOf` only *computes* the key: `storedText` runs in `key()`, which
   every entry point calls afterwards. Reading `keyOf` straight through the handle must therefore return
   the raw string, and only a draft or read refuses it. The fixture records both (`addressKeys`).
3. A handle outliving its attempt. Dropping a slot when an attempt stops declaring it (the original's
   `hydrate` calls `slot.drop()`) left the old handle reading "no such document" instead of the value or
   `released/ended`, because the original's handle keeps the slot object itself. The port keeps dropped
   slots in a `dropped` list and `need` searches both, which is the same observable behaviour; `end`'s
   `released/ended` read in `sealAndEnd` is what caught it.

## What is not ported

In rough dependency order. Line counts are the original's.

| Original | Lines | Why it is next or later |
| --- | --- | --- |
| `src/delta/tracker.ts` | 2,319 | ported in part: the gap list below names what the first cut leaves out |
| `src/documents` | 2,493 | **porting**: the addressing layer, transactions, definitions and address sources are in `documents/` and oracle-checked; the gap list below names what is left (the store side of persisted documents, jobs' staged changes, table writes, the asynchronous line) |
| `src/state` | ~2,700 | dependents, framed state, watches over documents |
| `src/host` | ~18,000 | the largest module: objects, attempts, admission, reload, staging, members, references |
| `src/link` | ~9,000 | two-sided links, binary codec, flow control, heartbeat |
| `src/remote` | ~5,000 | consumer side, holds, bindings, path |
| `src/store` | ~8,000 | backends, tables, queries, commit queue, outbox, migrations |
| `src/jobs`, `src/registries` | ~2,600 | persisted jobs, registries |
| `src/sync`, `src/telemetry-ingest`, `src/telemetry-sqlite` | ~3,000 | sync protocol, telemetry sinks |
| `src/node` | ~12,000 | Node-only: plugins, HTTP, workers, app kit. Likely out of scope for a single-threaded port |
| `src/react`, `src/tui`, `src/web`, `src/surfaces` | ~6,000 | UI bindings; the port has `pi-tui` but no React |

Also not ported from `delta`: the wire `encode`/`decode` with its path dictionary, and `diffRevisions`.
The ops and the applier are done; the codec is not.

### The tracker's gap list

`delta/tracker.rs` ports the value model and every op path the documents slice needs, and the oracle
verifies it. What it does not have, each because it is an optimisation or a proxy affordance rather than a
rule a caller depends on:

- **Writes through a container an object key was assigned.** The original tracks "placement":
  `draft.o = {x:1}; draft.o.y = 2` folds into one `s` op with `{x:1,y:2}`. The port refuses a write below an
  object key the same change wrote, with `TrackerError::Placement`, because a Rust draft has no proxy
  standing in for the assigned object to record the later write on; callers assign the finished container
  instead. Array elements are not affected: an element's node exists as soon as the element does, so
  writing through one works, including through one whose index a later splice moved, and both are in the
  oracle. An element the change *inserted* carries its writes inside the insert `p`, which is what the
  original's fold produces too.
- **Dense-region batching.** 256 neighbouring element writes of one array collapse into a single `p`. The
  port emits one op per element. Same document, more ops.
- **The reserved-key fold.** A write to `__proto__`, `constructor` or `prototype` is folded into one `s` at
  the ancestor, and `op.rs`'s applier refuses such a path outright, so a document that writes one cannot
  round-trip. Nothing in Chord writes one; the tracker emits the same `s` the original's fold produces at
  the ancestor only in the original's degenerate cases.
- **`sort`, `reverse`, `copyWithin`, `fill`.** The mutators the port has are `push`, `splice` (set, delete,
  append and length changes go through it) and set/delete on an object. `pieces.rs` can express a
  permutation, and `op.rs` can apply `m`, so adding them is a method each; the original's `sort` also
  deduplicates equal entries, which is the part to port carefully.
- **The replacement-noop check when the tracker moved on.** `prepareReplace` compares the new value with the
  tracked value at the moment it is called, which is the original's behaviour when the tracker has not
  changed since; the original re-reads the tracker's current value at materialization.
- **`MAX_DELTA_OPERATIONS` and the overflow to `r`.** A change that emits more than 4,096 ops becomes one
  replacement there. The port has no cap.

### The documents layer's gap list

`documents/` ports the whole in-memory documents layer: definitions, singleton and keyed slots, handles,
transactions, address sources, residency and keys. The oracle checks every one of those against the
original. What it does not have, each because it needs a layer the port does not have yet:

- **Persisted documents' store side.** `Documents::declare` refuses a `persist: true` definition with a
  declaration error rather than pretending to store it. Missing: `Persistence` (`read`/`decode`/`find`/
  `keys`/`stage`, `checkReadable`), `Stored`/`StoredChange`/`storedAfter`, the creation/change/retire
  writes, and `Persistence`'s version and fingerprint checks on load (`checkHost` needs a kind-of-key on
  a stored record; `KeyedSlot::readChanged`/`adopt_changed` for a host's own data change). The definition
  already carries `persist`, `checkpoint_when` and `CommitPersistence` so the store slice needs no change
  here.
- **Chord's own staged changes and table writes in a transaction.** The original's `Transaction` carries
  `stage`/`stageStore`/`staged` (a job's run records) and `TableChanges` (`get`/`page`/`rows`/`put`/
  `update`/`delete`/`updateWhere`/`deleteWhere`), the `StagedWrite` list, the store's `step` and
  `#refused`'s classification of a refused step. `Transaction::settle` exists but has nothing staged to
  tell; `commit` is synchronous and in memory. `CommitCounts` therefore reports `documents` and `ops`
  only: the original's `writes` and `rows` belong to the store.
- **The asynchronous line and `settled`.** The original's `Line` serializes holders that await (cold
  loads, key pages, eviction sweeps). A transaction here is synchronous, so nothing interleaves and
  `Documents::tx` needs no queue; a reentrant call is refused `invalid/reentrant` by the batch, which is
  what the original's `assertOutside` does too. `Documents::settled` has nothing to wait for and is not
  ported.
- **A cut of the transaction holding the line.** `Documents::fence` seals the token and every entry point
  observes it, but with no await point nothing outside a transaction's own call can reach the open one, so
  `Transaction::cut` is the state it sets and its refusals rather than the seal's own cut of a holder.
- **`DocumentsOwner`'s host parts.** `label`, `batch` and `context` are ported (`Core`); `store`, `fail`,
  `report` (a `transaction_cancelled` report to the host's `onError`) and `telemetry` are not, because
  there is no host. So a document the code cannot read does not fail a live object `broken` yet, and a
  commit records no `chord.commit` span or duration histogram.
- **Touched keys' pins.** `at(key)` (the factory's pin of a keyed document for an attempt, held until the
  next factory returns) needs the attempt that declares it. `KeyedSlot::watch` and every read work; only
  the pinning, and with it the "loaded before the object goes live" rule, is missing.
- **The residency clock.** `Residency` is complete as an idle structure with `due_at`/`sweep`, but only a
  persisted keyed document is ever idle, so nothing calls `touch` until the store slice lands.
- **A per-host batch.** The batch here is per `Documents`, not per host (the original's is one per host).
  Nothing in this layer can tell, since a batch's only observable effect is the frames one commit
  delivers; the host slice makes it shared.
- **Derives and subscribers over a document.** The original's `Source` also invalidates dependents (a
  derive) and feeds subscribers (a link's hold). `Source` here has the watch fan-out only; both arrive
  with `src/state`.
- **Four of the original's fourteen files.** `line.ts` is the asynchronous line (above), `persistence.ts`
  the store side (above), and `internal.ts`/`index.ts` are barrels: every name they re-export that this
  port has lives in `documents/mod.rs`'s `pub use`, so no behaviour is missing with them.

## The next three slices

**1. Documents' store side** (`src/documents/persistence.ts`, `keyed-slot.ts`'s cold paths, `src/store`
→ `store/`). This is what unblocks `durable`: a document that outlives the process. It needs the store
layer's engine (`createDocument`/`changeDocument`/`retireDocument`/`findDocument`/`loadDocument`/
`listDocumentKeys`) and the `Step`/`StagedWrite` vocabulary first, then `Persistence`, `Stored`,
`StoredChange` and `storedAfter` on top. The documents layer is already shaped for it: `StateOptions`
carries `persist` and `checkpoint_when`, `CommitPersistence` is a value, `KeyedSlot` has its resident
list, `SingletonSlot` its `stored` slot, and `Documents::declare` refuses a persisted definition in one
place. Oracle: the same scripted suite with a real store behind it, plus a load/decode/version-mismatch
case per definition.

**2. State and dependents** (`src/state` → `state/`). Dependents, framed state, the keyed watches over
a document, retirement. `Source` here has the watch fan-out; this slice adds `dependents` (a derive
reading a document), `subscribe` (a link's hold), and the `Framing`/`Retire` rules. Oracle: a scripted
document with several watches at different points of the commit stream, recording every listener call,
plus a derive over a document that a retirement invalidates.

**3. A host's objects** (`src/host/object.ts` and the documents' `DocumentsOwner` parts). The pieces this
slice defers — `fail`, `report` (`transaction_cancelled`), `telemetry` (the `chord.commit` span and
duration histogram), the per-host batch and `settled` — are all shapes the host supplies. Landing them
with a real object is cheaper than inventing stand-ins, and `Documents::tx` already takes the token and
context a host's attempt hands it.

After those three the crate can stand up slice 1's "one host, local objects" and the remaining slices
follow the plan's order.

## Conventions worth knowing before editing

- One concept per file, first line a comment saying what the file is for. The design's vocabulary
  (`params`, `binding`, `principal key`), no synonyms.
- Tagged unions for state and result. `ChordError`'s code carries its reason, so a forbidden
  code/reason pairing cannot be built.
- Context last: required args, then `&Context`, then optional.
- Caches: a `WeakMap` keyed by an owner whose lifetime the cache does not control is `cache::OwnerCache`
  (a weak handle, tested for eviction). A cache with exactly one owner is a field on that owner and
  needs no weak handle. `cache.rs` states the rule; do not add a module-level strong cache.
- String order that reaches a fingerprint or a wire text compares UTF-16 code units
  (`data::compare_strings`), not UTF-8 bytes: the two disagree for astral characters.
- Object property order is JavaScript's (array indexes first, ascending). `pi_schema::Value` implements
  it; `serde_json`'s map does not. A fixture whose result depends on property order therefore carries
  the order explicitly - as ordered pairs, or as `JSON.stringify` text that the test parses with
  `pi_schema::json::parse` (which is what the tracker fixture does for every value and every op list) -
  rather than relying on the JSON reader. Do not enable
  `serde_json`'s `preserve_order` to fix an order-sensitive comparison: cargo unifies features across a
  workspace, so it silently changes `serde_json`'s map for every other crate (it broke
  `pi-mcp/src/js_json.rs`'s test within one build).
- No async runtime and no timers. A deadline is a value the host drives; a microtask is a `deliver()`
  the owner calls. `watch.rs` explains its version of this.
- Add the module to `lib.rs` in the same change, and give it a test.
