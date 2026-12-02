// The structural diff: the smallest op batch that turns one JSON revision into another.
//
// The original is `src/delta/diff.ts`. A derive's frames and a framed source's frames carry the ops
// from the value a listener had to the value the batch left, so this is what turns "the value
// changed" into a delta. Two hard rules of the original's:
//
// * Identity first. `lhs === rhs` short-circuits every comparison, so an unchanged shared subtree
//   costs one pointer test and a container's width is walked only when something inside it changed.
//   A Rust `dpi_schema::Value` is `Rc`-shared, which is the same guarantee; [`same_value`] is the
//   original's `left === right || equalJson(left, right)`.
// * Bounded work, then a snapshot. Past 4,096 ops, or when the ops would cost more than the value
//   they build, the result is one `r` with the new revision: a snapshot is never wrong, only bigger.
//
// Every string offset and length here is in UTF-16 code units (`crate::data::js`), because the
// original slices with `String.prototype.slice` and the tracker's trim counts are in code units.

use dpi_schema::Value as JsonValue;

use crate::data::js::{code_units, slice_units};
use crate::delta::op::{Op, RESERVED_SEGMENTS, Seg};

/// How far back the append/trim probe looks for a shared prefix with the new text.
const DEFAULT_OVERLAP_SCAN: usize = 65_536;

/// The op count past which a batch becomes one replacement.
const MAX_DELTA_OPERATIONS: usize = 4_096;

/// The cell count past which the semantic (LCS) alignment is skipped.
const MAX_SEMANTIC_CELLS: usize = 65_536;

/// The candidate count past which identity anchors fall back to a greedy match.
const MAX_IDENTITY_CANDIDATES: usize = 200_000;

/// The cost past which a delta is compared with a snapshot at all.
const MAX_DELTA_COST: usize = 65_536;

/// One diff in progress: the ops emitted so far, and whether the batch overflowed.
struct Batch {
    ops: Vec<Op>,
    overflowed: bool,
}

impl Batch {
    fn new() -> Batch {
        Batch {
            ops: Vec::new(),
            overflowed: false,
        }
    }

    /// Emits one op, dropping the rest of the batch past the op cap.
    fn emit(&mut self, op: Op) {
        if self.overflowed {
            return;
        }
        if self.ops.len() >= MAX_DELTA_OPERATIONS {
            self.overflowed = true;
            return;
        }
        self.ops.push(op);
    }

    /// Emits `s` at `path`, or `r` when the path is the root.
    fn emit_set(&mut self, path: &[Seg], value: JsonValue) {
        if path.is_empty() {
            self.emit(Op::Replace(value));
        } else {
            self.emit(Op::Set(path.to_vec(), value));
        }
    }
}

/// Compute a compact operation batch from two immutable JSON revisions.
///
/// The ops apply to `before` and produce a value structurally equal to `after`.
pub fn diff_revisions(before: &JsonValue, after: &JsonValue) -> Vec<Op> {
    let mut batch = Batch::new();
    diff_value(before, after, &mut Vec::new(), &mut batch);
    if batch.overflowed {
        return vec![Op::Replace(after.clone())];
    }
    if batch.ops.is_empty() || matches!(batch.ops.first(), Some(Op::Replace(_))) {
        return batch.ops;
    }
    let mut delta_cost = 2;
    for op in &batch.ops {
        delta_cost += operation_cost(op) + 1;
    }
    if delta_cost < MAX_DELTA_COST {
        return batch.ops;
    }
    let snapshot_cost = json_cost(after) + 6;
    if delta_cost >= snapshot_cost {
        return vec![Op::Replace(after.clone())];
    }
    batch.ops
}

/// Whether two revisions are the same value: `===` or a structural comparison.
fn same_value(left: &JsonValue, right: &JsonValue) -> bool {
    left == right
}

/// Whether two revisions are the same *key*: `===`, which is object identity for containers.
///
/// The original keys a `Map` and an LCS by `===`; two equal objects that are not the same object
/// are two keys there, and the alignments below depend on that.
fn same_identity(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Object(left), JsonValue::Object(right)) => std::rc::Rc::ptr_eq(left, right),
        (JsonValue::Array(left), JsonValue::Array(right)) => std::rc::Rc::ptr_eq(left, right),
        (left, right) => left == right,
    }
}

fn is_container(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Array(_) | JsonValue::Object(_))
}

/// The diff of two values at `path`.
fn diff_value(before: &JsonValue, after: &JsonValue, path: &mut Vec<Seg>, batch: &mut Batch) {
    if same_value(before, after) || batch.overflowed {
        return;
    }
    if let (JsonValue::String(before), JsonValue::String(after)) = (before, after) {
        if !path.is_empty() {
            emit_string(before, after, path, batch);
            return;
        }
    }
    match (before, after) {
        (JsonValue::Array(before), JsonValue::Array(after)) => {
            diff_array(before, after, path, batch)
        }
        (JsonValue::Object(before), JsonValue::Object(after)) => {
            diff_object(before, after, path, batch)
        }
        _ => batch.emit_set(path, after.clone()),
    }
}

/// The diff of two arrays at `path`.
fn diff_array(before: &[JsonValue], after: &[JsonValue], path: &mut Vec<Seg>, batch: &mut Batch) {
    if before == after {
        return;
    }
    if before.len() == after.len()
        && before.len() > 1
        && !same_value(&before[0], &after[0])
        && !same_value(&before[before.len() - 1], &after[after.len() - 1])
    {
        if let Some(order) = permutation(before, after) {
            batch.emit(Op::Move {
                path: path.clone(),
                permutation: order,
            });
            return;
        }
    }
    diff_array_region(
        before,
        after,
        path,
        batch,
        0,
        before.len(),
        0,
        after.len(),
        0,
    );
}

/// The diff of one region of two arrays, both ends trimmed of equal runs first.
#[allow(clippy::too_many_arguments)]
fn diff_array_region(
    before: &[JsonValue],
    after: &[JsonValue],
    path: &mut Vec<Seg>,
    batch: &mut Batch,
    mut before_start: usize,
    mut before_end: usize,
    mut after_start: usize,
    mut after_end: usize,
    mut output_start: usize,
) {
    if batch.overflowed {
        return;
    }
    while before_start < before_end
        && after_start < after_end
        && same_value(&before[before_start], &after[after_start])
    {
        before_start += 1;
        after_start += 1;
        output_start += 1;
    }
    while before_start < before_end
        && after_start < after_end
        && same_value(&before[before_end - 1], &after[after_end - 1])
    {
        before_end -= 1;
        after_end -= 1;
    }
    let before_count = before_end.saturating_sub(before_start);
    let after_count = after_end.saturating_sub(after_start);
    if before_count == 0 && after_count == 0 {
        return;
    }
    if before_count == 0 || after_count == 0 {
        batch.emit(Op::Patch {
            path: path.clone(),
            index: output_start as u64,
            delete: before_count as u64,
            items: after[after_start..after_end].to_vec(),
        });
        return;
    }

    if before_count == after_count {
        let mut positional: Vec<ArrayMatch> = Vec::new();
        for offset in 0..before_count {
            if same_value(&before[before_start + offset], &after[after_start + offset]) {
                positional.push((before_start + offset, after_start + offset));
            }
        }
        if !positional.is_empty() {
            process_array_matches(
                before,
                after,
                path,
                batch,
                before_start,
                before_end,
                after_start,
                after_end,
                output_start,
                &positional,
            );
            return;
        }
    }

    if let Some(subsequence) = identity_subsequence(
        before,
        before_start,
        before_end,
        after,
        after_start,
        after_end,
    ) {
        if !subsequence.is_empty() {
            process_array_matches(
                before,
                after,
                path,
                batch,
                before_start,
                before_end,
                after_start,
                after_end,
                output_start,
                &subsequence,
            );
            return;
        }
    }

    let identity = identity_anchors(
        before,
        before_start,
        before_end,
        after,
        after_start,
        after_end,
    );
    if !identity.is_empty() {
        process_array_matches(
            before,
            after,
            path,
            batch,
            before_start,
            before_end,
            after_start,
            after_end,
            output_start,
            &identity,
        );
        return;
    }

    if let Some(semantic) = lcs_matches(
        &before[before_start..before_end],
        &after[after_start..after_end],
        semantically_aligned,
        MAX_SEMANTIC_CELLS,
    ) {
        if !semantic.is_empty() {
            let absolute: Vec<ArrayMatch> = semantic
                .iter()
                .map(|(before_index, after_index)| {
                    (before_start + before_index, after_start + after_index)
                })
                .collect();
            process_array_matches(
                before,
                after,
                path,
                batch,
                before_start,
                before_end,
                after_start,
                after_end,
                output_start,
                &absolute,
            );
            return;
        }
    }

    if before_count == 1 && after_count == 1 {
        path.push(Seg::Index(output_start as u64));
        diff_value(&before[before_start], &after[after_start], path, batch);
        path.pop();
        return;
    }
    batch.emit(Op::Patch {
        path: path.clone(),
        index: output_start as u64,
        delete: before_count as u64,
        items: after[after_start..after_end].to_vec(),
    });
}

/// A matched pair of positions: one in the old array, one in the new.
type ArrayMatch = (usize, usize);

/// Diffs the gaps between matched pairs, then each pair's contents.
#[allow(clippy::too_many_arguments)]
fn process_array_matches(
    before: &[JsonValue],
    after: &[JsonValue],
    path: &mut Vec<Seg>,
    batch: &mut Batch,
    before_start: usize,
    before_end: usize,
    after_start: usize,
    after_end: usize,
    output_start: usize,
    matches: &[ArrayMatch],
) {
    let mut before_at = before_start;
    let mut after_at = after_start;
    let mut output_at = output_start;
    for (before_match, after_match) in matches {
        if batch.overflowed {
            return;
        }
        diff_array_region(
            before,
            after,
            path,
            batch,
            before_at,
            *before_match,
            after_at,
            *after_match,
            output_at,
        );
        output_at += after_match - after_at;
        if !same_value(&before[*before_match], &after[*after_match]) {
            path.push(Seg::Index(output_at as u64));
            diff_value(&before[*before_match], &after[*after_match], path, batch);
            path.pop();
        }
        output_at += 1;
        before_at = before_match + 1;
        after_at = after_match + 1;
    }
    if !batch.overflowed {
        diff_array_region(
            before, after, path, batch, before_at, before_end, after_at, after_end, output_at,
        );
    }
}

/// The order that turns `before` into `after` when the two hold the same elements, if one does.
///
/// Keys are `===`, as the original's `Map` keys are: two equal objects that are not the same object
/// are two different elements.
fn permutation(before: &[JsonValue], after: &[JsonValue]) -> Option<Vec<u64>> {
    if before.len() != after.len() {
        return None;
    }
    let mut positions: Vec<(&JsonValue, Vec<usize>, usize)> = Vec::new();
    for (index, value) in before.iter().enumerate() {
        match positions
            .iter_mut()
            .find(|(candidate, _, _)| same_identity(candidate, value))
        {
            Some((_, indices, _)) => indices.push(index),
            None => positions.push((value, vec![index], 0)),
        }
    }
    let mut result = Vec::with_capacity(after.len());
    for value in after {
        let Some((_, indices, used)) = positions
            .iter_mut()
            .find(|(candidate, _, _)| same_identity(candidate, value))
        else {
            return None;
        };
        if *used == indices.len() {
            return None;
        }
        result.push(indices[*used] as u64);
        *used += 1;
    }
    Some(result)
}

/// The diff of two strings at `path`: an append, a trim and an append, or a set.
fn emit_string(before: &str, after: &str, path: &mut Vec<Seg>, batch: &mut Batch) {
    if before == after {
        return;
    }
    let before_units = code_units(before);
    if code_units(after) > before_units && slice_units(after, 0, before_units) == before {
        batch.emit(Op::Append(
            path.clone(),
            slice_units(after, before_units, code_units(after)),
        ));
        return;
    }
    let shared = overlap(before, after, DEFAULT_OVERLAP_SCAN);
    if shared == 0 {
        batch.emit(Op::Set(path.clone(), JsonValue::string(after)));
        return;
    }
    batch.emit(Op::Trim(path.clone(), (before_units - shared) as u64));
    let after_units = code_units(after);
    if after_units > shared {
        batch.emit(Op::Append(
            path.clone(),
            slice_units(after, shared, after_units),
        ));
    }
}

/// How many code units the end of `a` and the start of `b` share.
///
/// The original scans the last `scan` units of `a` for `b`'s head: first a long head (few candidates,
/// and it finds the big overlap a rolling window produces), then one unit, which finds any overlap at
/// the cost of more candidates. A run of one repeated character makes a long head match everywhere,
/// so the candidate list is bounded; giving up returns 0, which emits a set: larger, never wrong.
fn overlap(a: &str, b: &str, scan: usize) -> usize {
    let a_units: Vec<u16> = a.encode_utf16().collect();
    let b_units: Vec<u16> = b.encode_utf16().collect();
    if a_units.is_empty() || b_units.is_empty() || scan == 0 {
        return 0;
    }
    let tail_start = a_units.len().saturating_sub(scan);
    let tail = &a_units[tail_start..];
    const PROBE: usize = 64;
    const MAX_CANDIDATES: usize = 8;
    for head in [PROBE.min(b_units.len()), 1] {
        if head == 0 {
            continue;
        }
        let head_units = &b_units[..head];
        let mut tried = 0usize;
        let mut at = 0usize;
        while at + head_units.len() <= tail.len() {
            if &tail[at..at + head_units.len()] == head_units {
                tried += 1;
                if tried > MAX_CANDIDATES {
                    break;
                }
                let count = tail.len() - at;
                if count <= b_units.len() && tail[at..] == b_units[..count] {
                    return count;
                }
            }
            at += 1;
        }
        if head == 1 {
            break;
        }
    }
    0
}

/// The diff of two objects at `path`: each key of the new one, then each key the old one lost.
fn diff_object(
    before: &dpi_schema::value::Object,
    after: &dpi_schema::value::Object,
    path: &mut Vec<Seg>,
    batch: &mut Batch,
) {
    let reserved = before
        .iter()
        .chain(after.iter())
        .any(|(key, _)| RESERVED_SEGMENTS.contains(&&**key));
    if reserved {
        // Assigning one of these reaches the prototype chain, so no member op may target it: one set
        // at the ancestor instead.
        if before != after {
            batch.emit_set(path, JsonValue::Object(std::rc::Rc::new(after.clone())));
        }
        return;
    }
    for (key, value) in after.iter() {
        if batch.overflowed {
            return;
        }
        match before.get(key) {
            Some(before_value) => {
                path.push(Seg::Key(key.to_string()));
                diff_value(before_value, value, path, batch);
                path.pop();
            }
            None => {
                path.push(Seg::Key(key.to_string()));
                batch.emit_set(path, value.clone());
                path.pop();
            }
        }
    }
    for (key, _) in before.iter() {
        if batch.overflowed {
            return;
        }
        if !after.has(key) {
            path.push(Seg::Key(key.to_string()));
            batch.emit(Op::Delete(path.clone()));
            path.pop();
        }
    }
}

/// Whether two values are the same or hold a shared container in the same place: the semantic
/// alignment an LCS is allowed to match on.
fn semantically_aligned(left: &JsonValue, right: &JsonValue) -> bool {
    if same_value(left, right) {
        return true;
    }
    match (left, right) {
        (JsonValue::Array(left), JsonValue::Array(right)) => {
            if left.len() != right.len() {
                return false;
            }
            left.iter()
                .enumerate()
                .any(|(index, value)| is_container(value) && same_identity(value, &right[index]))
        }
        (JsonValue::Object(left), JsonValue::Object(right)) => left.iter().any(|(key, value)| {
            is_container(value)
                && right
                    .get(key)
                    .is_some_and(|other| same_identity(value, other))
        }),
        _ => false,
    }
}

/// The longest common subsequence of two arrays under `equal`, as matched positions.
fn lcs_matches(
    before: &[JsonValue],
    after: &[JsonValue],
    equal: fn(&JsonValue, &JsonValue) -> bool,
    max_cells: usize,
) -> Option<Vec<ArrayMatch>> {
    if before.is_empty() || after.is_empty() {
        return Some(Vec::new());
    }
    if before.len().saturating_mul(after.len()) > max_cells {
        return None;
    }
    let width = after.len() + 1;
    let mut lengths = vec![0u32; (before.len() + 1) * width];
    for left in (0..before.len()).rev() {
        for right in (0..after.len()).rev() {
            let at = left * width + right;
            lengths[at] = if equal(&before[left], &after[right]) {
                lengths[(left + 1) * width + right + 1] + 1
            } else {
                lengths[(left + 1) * width + right].max(lengths[left * width + right + 1])
            };
        }
    }
    let mut matches = Vec::new();
    let mut left = 0usize;
    let mut right = 0usize;
    while left < before.len() && right < after.len() {
        if equal(&before[left], &after[right])
            && lengths[left * width + right] == lengths[(left + 1) * width + right + 1] + 1
        {
            matches.push((left, right));
            left += 1;
            right += 1;
        } else if lengths[(left + 1) * width + right] >= lengths[left * width + right + 1] {
            left += 1;
        } else {
            right += 1;
        }
    }
    Some(matches)
}

/// The first index at or after which `values` holds something not less than `value`.
fn lower_bound(values: &[usize], value: usize) -> usize {
    let mut low = 0;
    let mut high = values.len();
    while low < high {
        let middle = (low + high) / 2;
        if values[middle] < value {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}

/// The identity match of two regions of different lengths, when one is a subsequence of the other.
fn identity_subsequence(
    before: &[JsonValue],
    before_start: usize,
    before_end: usize,
    after: &[JsonValue],
    after_start: usize,
    after_end: usize,
) -> Option<Vec<ArrayMatch>> {
    let before_count = before_end.saturating_sub(before_start);
    let after_count = after_end.saturating_sub(after_start);
    let mut matches = Vec::new();
    if after_count < before_count {
        let mut before_index = before_start;
        for after_index in after_start..after_end {
            while before_index < before_end
                && !same_identity(&before[before_index], &after[after_index])
            {
                before_index += 1;
            }
            if before_index == before_end {
                return None;
            }
            matches.push((before_index, after_index));
            before_index += 1;
        }
        return Some(matches);
    }
    if before_count < after_count {
        let mut after_index = after_start;
        for before_index in before_start..before_end {
            while after_index < after_end
                && !same_identity(&before[before_index], &after[after_index])
            {
                after_index += 1;
            }
            if after_index == after_end {
                return None;
            }
            matches.push((before_index, after_index));
            after_index += 1;
        }
        return Some(matches);
    }
    None
}

/// Identity anchors found greedily: for each element of the new region, its first unused position
/// in the old one after the previous match.
fn greedy_identity_anchors(
    positions: &[(&JsonValue, Vec<usize>)],
    after: &[JsonValue],
    after_start: usize,
    after_end: usize,
) -> Vec<ArrayMatch> {
    let mut matches = Vec::new();
    let mut previous: Option<usize> = None;
    for after_index in after_start..after_end {
        let Some((_, candidates)) = positions
            .iter()
            .find(|(value, _)| same_identity(value, &after[after_index]))
        else {
            continue;
        };
        let from = previous.map_or(0, |previous| previous + 1);
        let at = lower_bound(candidates, from);
        let Some(before_index) = candidates.get(at) else {
            continue;
        };
        matches.push((*before_index, after_index));
        previous = Some(*before_index);
    }
    matches
}

/// The longest increasing run of identity matches between two regions.
fn identity_anchors(
    before: &[JsonValue],
    before_start: usize,
    before_end: usize,
    after: &[JsonValue],
    after_start: usize,
    after_end: usize,
) -> Vec<ArrayMatch> {
    let mut positions: Vec<(&JsonValue, Vec<usize>)> = Vec::new();
    for index in before_start..before_end {
        match positions
            .iter_mut()
            .find(|(value, _)| same_identity(value, &before[index]))
        {
            Some((_, indices)) => indices.push(index),
            None => positions.push((&before[index], vec![index])),
        }
    }
    let mut candidate_count = 0usize;
    for index in after_start..after_end {
        candidate_count += positions
            .iter()
            .find(|(value, _)| same_identity(value, &after[index]))
            .map_or(0, |(_, indices)| indices.len());
        if candidate_count > MAX_IDENTITY_CANDIDATES {
            return greedy_identity_anchors(&positions, after, after_start, after_end);
        }
    }
    if candidate_count == 0 {
        return Vec::new();
    }

    let mut candidates: Vec<(usize, usize, isize)> = Vec::new();
    let mut tails: Vec<usize> = Vec::new();
    let mut tail_values: Vec<usize> = Vec::new();
    for after_index in after_start..after_end {
        let Some((_, before_positions)) = positions
            .iter()
            .find(|(value, _)| same_identity(value, &after[after_index]))
        else {
            continue;
        };
        for index in (0..before_positions.len()).rev() {
            let before_index = before_positions[index];
            let at = lower_bound(&tail_values, before_index);
            let candidate_index = candidates.len();
            candidates.push((
                before_index,
                after_index,
                if at == 0 { -1 } else { tails[at - 1] as isize },
            ));
            if at == tails.len() {
                tails.push(candidate_index);
                tail_values.push(before_index);
            } else {
                tails[at] = candidate_index;
                tail_values[at] = before_index;
            }
        }
    }
    let mut matches = Vec::new();
    let mut candidate_index: isize = tails.last().map_or(-1, |last| *last as isize);
    while candidate_index >= 0 {
        let (before_index, after_index, previous) = candidates[candidate_index as usize];
        matches.push((before_index, after_index));
        candidate_index = previous;
    }
    matches.reverse();
    matches
}

/// One JSON value's serialized width: how the original decides a delta is worth sending.
fn json_cost(value: &JsonValue) -> usize {
    match value {
        JsonValue::Null | JsonValue::Undefined => 4,
        JsonValue::Bool(value) => {
            if *value {
                4
            } else {
                5
            }
        }
        JsonValue::Number(number) => dpi_schema::jsnum::number_to_string(*number).len(),
        JsonValue::String(text) => code_units(text) + 2,
        JsonValue::BigInt(value) => format!("{value:?}").len(),
        JsonValue::Bytes(bytes) => bytes.len() + 2,
        JsonValue::Array(items) => {
            let mut cost = 2;
            for (index, item) in items.iter().enumerate() {
                cost += json_cost(item) + usize::from(index != 0);
            }
            cost
        }
        JsonValue::Object(object) => {
            let mut cost = 2;
            for (index, (key, value)) in object.iter().enumerate() {
                cost += code_units(key) + 3 + json_cost(value) + usize::from(index != 0);
            }
            cost
        }
    }
}

/// One path's serialized width.
fn path_cost(path: &[Seg]) -> usize {
    let mut cost = 2;
    for (index, segment) in path.iter().enumerate() {
        let width = match segment {
            Seg::Key(key) => code_units(key) + 2,
            Seg::Index(index) => index.to_string().len(),
        };
        cost += width + usize::from(index != 0);
    }
    cost
}

/// One op's serialized width.
fn operation_cost(op: &Op) -> usize {
    match op {
        Op::Replace(value) => 6 + json_cost(value),
        Op::Set(path, value) => 7 + path_cost(path) + json_cost(value),
        Op::Delete(path) => 6 + path_cost(path),
        Op::Append(path, text) => 7 + path_cost(path) + code_units(text) + 2,
        Op::Trim(path, count) => 7 + path_cost(path) + count.to_string().len(),
        Op::Patch {
            path,
            index,
            delete,
            items,
        } => {
            10 + path_cost(path)
                + index.to_string().len()
                + delete.to_string().len()
                + json_cost(&JsonValue::array(items.clone()))
        }
        Op::Move { path, permutation } => {
            7 + path_cost(path)
                + json_cost(&JsonValue::array(
                    permutation
                        .iter()
                        .map(|index| JsonValue::number(*index as f64))
                        .collect::<Vec<_>>(),
                ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta::apply;

    fn key(name: &str) -> Seg {
        Seg::Key(name.to_string())
    }

    fn object(entries: Vec<(&str, JsonValue)>) -> JsonValue {
        JsonValue::object(entries)
    }

    /// The diff's ops, applied to `before`, equal `after`.
    fn round_trip(before: JsonValue, after: JsonValue) -> Vec<Op> {
        let ops = diff_revisions(&before, &after);
        let applied = apply(&before, &ops).expect("the diff applies");
        assert_eq!(
            dpi_schema::json::stringify(&applied),
            dpi_schema::json::stringify(&after),
            "ops {ops:?}"
        );
        ops
    }

    #[test]
    fn an_unchanged_value_emits_nothing_and_a_changed_leaf_one_set() {
        assert!(
            diff_revisions(
                &object(vec![("a", JsonValue::number(1.0))]),
                &object(vec![("a", JsonValue::number(1.0))])
            )
            .is_empty()
        );
        let ops = round_trip(
            object(vec![("a", JsonValue::number(1.0))]),
            object(vec![("a", JsonValue::number(2.0))]),
        );
        assert_eq!(ops, vec![Op::Set(vec![key("a")], JsonValue::number(2.0))]);
    }

    #[test]
    fn a_root_replacement_of_another_kind_and_a_deep_object_write() {
        let ops = round_trip(
            object(vec![("a", JsonValue::number(1.0))]),
            object(vec![("a", JsonValue::number(2.0)), ("b", JsonValue::Null)]),
        );
        assert_eq!(
            ops,
            vec![
                Op::Set(vec![key("a")], JsonValue::number(2.0)),
                Op::Set(vec![key("b")], JsonValue::Null),
            ]
        );
        let ops = round_trip(
            object(vec![
                ("a", JsonValue::number(1.0)),
                ("b", JsonValue::number(2.0)),
            ]),
            object(vec![("b", JsonValue::number(2.0))]),
        );
        assert_eq!(ops, vec![Op::Delete(vec![key("a")])]);
    }

    #[test]
    fn a_string_append_is_an_append_and_a_shared_suffix_a_trim() {
        let ops = round_trip(
            object(vec![("text", JsonValue::string("hello"))]),
            object(vec![("text", JsonValue::string("hello world"))]),
        );
        assert_eq!(
            ops,
            vec![Op::Append(vec![key("text")], " world".to_string())]
        );
        let ops = round_trip(
            object(vec![("text", JsonValue::string("say hello"))]),
            object(vec![("text", JsonValue::string("hello"))]),
        );
        assert_eq!(ops, vec![Op::Trim(vec![key("text")], 4)]);
        // Nothing shared: one set.
        let ops = round_trip(
            object(vec![("text", JsonValue::string("aaa"))]),
            object(vec![("text", JsonValue::string("bbb"))]),
        );
        assert_eq!(
            ops,
            vec![Op::Set(vec![key("text")], JsonValue::string("bbb"))]
        );
    }

    #[test]
    fn an_array_push_splice_and_reorder() {
        let list = |items: Vec<&str>| {
            JsonValue::array(items.into_iter().map(JsonValue::string).collect::<Vec<_>>())
        };
        let ops = round_trip(
            object(vec![("list", list(vec!["a", "b"]))]),
            object(vec![("list", list(vec!["a", "b", "c"]))]),
        );
        assert_eq!(
            ops,
            vec![Op::Patch {
                path: vec![key("list")],
                index: 2,
                delete: 0,
                items: vec![JsonValue::string("c")],
            }]
        );
        // A reorder of the same elements is one move.
        let ops = round_trip(
            object(vec![("list", list(vec!["a", "b", "c"]))]),
            object(vec![("list", list(vec!["c", "a", "b"]))]),
        );
        assert_eq!(
            ops,
            vec![Op::Move {
                path: vec![key("list")],
                permutation: vec![2, 0, 1],
            }]
        );
    }

    #[test]
    fn the_root_may_be_replaced_and_a_reserved_key_is_one_set_at_its_ancestor() {
        let ops = round_trip(
            JsonValue::number(1.0),
            object(vec![("a", JsonValue::number(1.0))]),
        );
        assert_eq!(
            ops,
            vec![Op::Replace(object(vec![("a", JsonValue::number(1.0))]))]
        );
        // A reserved key is never the target of a member op: the ancestor is set whole.
        let ops = round_trip(
            object(vec![("safe", object(Vec::new()))]),
            object(vec![(
                "safe",
                JsonValue::object(vec![("__proto__", JsonValue::number(1.0))]),
            )]),
        );
        assert_eq!(
            ops,
            vec![Op::Set(
                vec![key("safe")],
                object(vec![("__proto__", JsonValue::number(1.0))])
            )]
        );
    }

    #[test]
    fn a_batch_past_the_cap_becomes_one_replacement() {
        let before = object(Vec::new());
        let after = JsonValue::object(
            (0..MAX_DELTA_OPERATIONS + 10)
                .map(|index| (format!("k{index}"), JsonValue::number(index as f64)))
                .collect::<Vec<_>>(),
        );
        let ops = diff_revisions(&before, &after);
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0], Op::Replace(_)));
    }

    #[test]
    fn an_overlap_compares_code_units_and_gives_up_on_repetition() {
        // A shared tail `"b"`, one code unit.
        assert_eq!(overlap("ab", "b", DEFAULT_OVERLAP_SCAN), 1);
        assert_eq!(overlap("", "b", DEFAULT_OVERLAP_SCAN), 0);
        assert_eq!(overlap("a", "", DEFAULT_OVERLAP_SCAN), 0);
        // An astral character is two code units; the overlap is measured in code units.
        assert_eq!(overlap("a\u{1F600}", "\u{1F600}b", DEFAULT_OVERLAP_SCAN), 2);
    }
}
