// The pending queue: the ops a slow consumer of one state has not taken yet, folded while they wait.
//
// Design §11, "Watchables": "a listener still busy with an earlier frame gets the commits made meanwhile as
// one call, from the pending queue: ops stay raw and are folded through a leaf index (a map from path to the
// last pending append or primitive set; a new one on that path merges into it; any structural op clears the
// map; `r` drops everything before it); past 10,000 pending ops only 'replace with the current value' is
// kept".
//
// The same queue holds a link hold's ops while its state window is full (§3), which is why it lives in Delta
// and not in a watch: one implementation, one folding rule, one overflow.
//
// The folding is what makes a slow consumer cheap: a busy listener that missed 500 commits of one counter
// gets one `s` op, not 500. It is also the one place where an op's shape is read without being applied, so a
// leaf merge only touches the two verbs it knows.

use std::collections::HashMap;

use dpi_schema::Value as JsonValue;

use crate::delta::op::{Op, Path, Seg};

/// Pending ops past which only "replace with the current value" stays pending.
pub const MAX_PENDING_OPS: usize = 10_000;

/// What [`PendingOps::take`] hands over: the folded ops, or a replacement request after an overflow.
#[derive(Clone, Debug, PartialEq)]
pub enum PendingTake {
    /// The folded ops, in order.
    Ops(Vec<Op>),
    /// The queue overflowed: the owner sends a root replacement with the current value instead.
    Replace,
}

/// One state's pending ops for one consumer.
#[derive(Default)]
pub struct PendingOps {
    state: State,
}

#[derive(Default)]
enum State {
    /// Nothing pending.
    #[default]
    Empty,
    /// One batch, kept as it was received: a consumer that keeps up never pays for folding.
    Batch(Vec<Op>),
    /// Several batches folded, with the leaf index.
    Folding(Folding),
    /// Overflowed: nothing more accumulates until `take` or a batch that starts with `r`.
    Replace,
}

/// The folded form: the ops so far, and the path key of each path's last leaf op.
struct Folding {
    ops: Vec<Op>,
    leaves: HashMap<String, usize>,
}

impl PendingOps {
    /// An empty queue.
    pub fn new() -> PendingOps {
        PendingOps {
            state: State::Empty,
        }
    }

    /// Lists the ops of one commit.
    ///
    /// A batch that starts with `r` (the tracker's and a diff's only place for it) drops everything pending,
    /// an overflow included, and is kept as it was received.
    pub fn push(&mut self, ops: Vec<Op>) {
        if ops.is_empty() {
            return;
        }
        if matches!(ops.first(), Some(Op::Replace(_))) {
            self.state = State::Batch(ops);
            return;
        }
        match std::mem::replace(&mut self.state, State::Empty) {
            State::Empty => self.state = State::Batch(ops),
            State::Batch(received) => {
                let mut folding = Folding {
                    ops: Vec::new(),
                    leaves: HashMap::new(),
                };
                // A fold that overflows leaves the queue in `Replace`; keeping the folding would undo it.
                if self.fold(received, &mut folding) && self.fold(ops, &mut folding) {
                    self.state = State::Folding(folding);
                }
            }
            State::Folding(mut folding) => {
                if self.fold(ops, &mut folding) {
                    self.state = State::Folding(folding);
                }
            }
            State::Replace => self.state = State::Replace,
        }
    }

    /// The number of pending ops after folding; 1 once overflowed (the replacement the owner sends).
    ///
    /// One batch is counted as received, so a single commit larger than [`MAX_PENDING_OPS`] counts in full
    /// until a second one arrives and overflows.
    pub fn size(&self) -> usize {
        match &self.state {
            State::Empty => 0,
            State::Replace => 1,
            State::Batch(ops) => ops.len(),
            State::Folding(folding) => folding.ops.len(),
        }
    }

    /// Whether nothing is pending.
    pub fn is_empty(&self) -> bool {
        self.size() == 0
    }

    /// Hands over everything pending and starts empty.
    pub fn take(&mut self) -> PendingTake {
        match std::mem::replace(&mut self.state, State::Empty) {
            State::Empty => PendingTake::Ops(Vec::new()),
            State::Batch(ops) => PendingTake::Ops(ops),
            State::Folding(folding) => PendingTake::Ops(folding.ops),
            State::Replace => PendingTake::Replace,
        }
    }

    /// Drops everything pending: a failure or a termination discards what a consumer would have received.
    pub fn clear(&mut self) {
        self.state = State::Empty;
    }

    /// Folds `ops` into `folding`; false once the queue overflowed into `replace`.
    fn fold(&mut self, ops: Vec<Op>, folding: &mut Folding) -> bool {
        for op in ops {
            match &op {
                Op::Replace(_) => {
                    folding.ops.clear();
                    folding.leaves.clear();
                }
                Op::Append(path, _) => {
                    if merge_leaf(&op, folding) {
                        continue;
                    }
                    let _ = path;
                }
                Op::Set(path, value) => {
                    let primitive = is_primitive(value);
                    let _ = path;
                    if primitive {
                        if merge_leaf(&op, folding) {
                            continue;
                        }
                    } else if !folding.leaves.is_empty() {
                        folding.leaves.clear();
                    }
                }
                _ => {
                    if !folding.leaves.is_empty() {
                        folding.leaves.clear();
                    }
                }
            }
            folding.ops.push(op);
            if folding.ops.len() > MAX_PENDING_OPS {
                self.state = State::Replace;
                return false;
            }
        }
        true
    }
}

fn is_primitive(value: &JsonValue) -> bool {
    !matches!(value, JsonValue::Array(_) | JsonValue::Object(_))
}

/// Merges the leaf op `op` into the last pending leaf op on its path, or indexes it at the position it is
/// about to be pushed to. True when merged.
fn merge_leaf(op: &Op, folding: &mut Folding) -> bool {
    let key = path_key(op.path());
    if let Some(at) = folding.leaves.get(&key).copied() {
        if let Some(merged) = merge(&folding.ops[at], op) {
            folding.ops[at] = merged;
            return true;
        }
    }
    folding.leaves.insert(key, folding.ops.len());
    false
}

/// The key of a path in the leaf index.
///
/// Injective, as merging two distinct paths would lose a write: `["a.b"]` and `["a", "b"]` are different
/// keys. A number and its string (`1`, `"1"`) may share one: within one index lifetime a parent is either an
/// array or an object, as changing it is a structural op that clears the index.
fn path_key(path: &[Seg]) -> String {
    let mut key = String::new();
    for segment in path {
        match segment {
            Seg::Key(text) => {
                key.push('k');
                key.push_str(text);
            }
            Seg::Index(index) => {
                key.push('i');
                key.push_str(&index.to_string());
            }
        }
        key.push('\u{1}');
    }
    key
}

/// `next` folded into `previous` (same path), or `None` when they do not fold.
fn merge(previous: &Op, next: &Op) -> Option<Op> {
    if let Op::Set(_, _) = next {
        return Some(next.clone());
    }
    let Op::Append(path, text) = next else {
        return None;
    };
    match previous {
        Op::Append(previous_path, previous_text) => Some(Op::Append(
            previous_path.clone(),
            format!("{previous_text}{text}"),
        )),
        // Only a string set takes an append; the tracker never appends to another primitive.
        Op::Set(previous_path, JsonValue::String(previous_text)) => Some(Op::Set(
            previous_path.clone(),
            JsonValue::string(format!("{previous_text}{text}")),
        )),
        _ => {
            let _ = path;
            None
        }
    }
}

/// The path of a leaf op, for a caller that reads one: unused by the queue itself.
pub fn leaf_path(op: &Op) -> Option<&Path> {
    match op {
        Op::Append(path, _) | Op::Set(path, _) => Some(path),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> Seg {
        Seg::Key(name.to_string())
    }

    fn number(value: f64) -> JsonValue {
        JsonValue::number(value)
    }

    #[test]
    fn one_batch_is_kept_as_received() {
        let mut queue = PendingOps::new();
        let ops = vec![Op::Set(vec![key("a")], number(1.0))];
        queue.push(ops.clone());
        assert_eq!(queue.size(), 1);
        assert_eq!(queue.take(), PendingTake::Ops(ops));
        assert!(queue.is_empty());
    }

    #[test]
    fn two_primitive_sets_of_one_path_fold_into_the_newest() {
        let mut queue = PendingOps::new();
        queue.push(vec![Op::Set(vec![key("a")], number(1.0))]);
        queue.push(vec![Op::Set(vec![key("a")], number(2.0))]);
        assert_eq!(queue.size(), 1);
        assert_eq!(
            queue.take(),
            PendingTake::Ops(vec![Op::Set(vec![key("a")], number(2.0))])
        );
    }

    #[test]
    fn appends_to_one_path_join_and_an_append_after_a_string_set_appends_into_it() {
        let mut queue = PendingOps::new();
        queue.push(vec![Op::Append(vec![key("t")], "a".into())]);
        queue.push(vec![Op::Append(vec![key("t")], "b".into())]);
        assert_eq!(
            queue.take(),
            PendingTake::Ops(vec![Op::Append(vec![key("t")], "ab".into())])
        );
        let mut queue = PendingOps::new();
        queue.push(vec![Op::Set(vec![key("t")], JsonValue::string("x"))]);
        queue.push(vec![Op::Append(vec![key("t")], "y".into())]);
        assert_eq!(
            queue.take(),
            PendingTake::Ops(vec![Op::Set(vec![key("t")], JsonValue::string("xy"))])
        );
    }

    #[test]
    fn a_structural_op_clears_the_leaf_index_so_a_later_leaf_does_not_fold_into_a_stale_one() {
        let mut queue = PendingOps::new();
        queue.push(vec![Op::Set(vec![key("a")], number(1.0))]);
        queue.push(vec![Op::Delete(vec![key("b")])]);
        queue.push(vec![Op::Set(vec![key("a")], number(2.0))]);
        // The delete cleared the index, so both sets survive in order.
        assert_eq!(queue.size(), 3);
    }

    #[test]
    fn a_batch_that_starts_with_a_replacement_drops_everything_pending() {
        let mut queue = PendingOps::new();
        queue.push(vec![Op::Set(vec![key("a")], number(1.0))]);
        queue.push(vec![Op::Set(vec![key("a")], number(2.0))]);
        let replacement = vec![Op::Replace(JsonValue::Null)];
        queue.push(replacement.clone());
        assert_eq!(queue.take(), PendingTake::Ops(replacement));
    }

    #[test]
    fn past_the_limit_only_a_replacement_stays() {
        let mut queue = PendingOps::new();
        // A structural op per batch, so nothing folds away.
        for _ in 0..=MAX_PENDING_OPS {
            queue.push(vec![Op::Delete(vec![key("x")])]);
        }
        assert_eq!(queue.size(), 1);
        assert_eq!(queue.take(), PendingTake::Replace);
    }

    #[test]
    fn leaf_ops_on_different_paths_commute_and_both_stay() {
        let mut queue = PendingOps::new();
        queue.push(vec![Op::Set(vec![key("a")], number(1.0))]);
        queue.push(vec![Op::Set(vec![key("b")], number(2.0))]);
        assert_eq!(queue.size(), 2);
        assert_eq!(
            queue.take(),
            PendingTake::Ops(vec![
                Op::Set(vec![key("a")], number(1.0)),
                Op::Set(vec![key("b")], number(2.0)),
            ])
        );
    }
}
