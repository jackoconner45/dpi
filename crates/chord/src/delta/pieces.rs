// The array overlay's piece list: which element of which sequence each logical position holds, and the
// splice plan a batch of edits derives from it.
//
// An array draft never copies the array. It keeps a list of pieces: a run of consecutive logical
// positions whose values come from the base array (`Base`) or from one insert (`Insert(source)`),
// each read at `start + step * offset`. Appending to a 100,000-element array adds one piece, and the
// logical length is the sum of the piece lengths.
//
// The original (`tracker.ts`) keeps the same pieces in an implicit treap keyed by priority, so a
// splice costs O(log pieces). This port keeps them in a plain list: a splice costs O(pieces), which is
// the number of runs one transaction's edits produced, not the length of the array. That is the
// property the treap bought, and a list gets it without the tree, the priorities or the cached
// flattening.
//
// `merge` is the invariant the original maintains everywhere a plan is derived: adjacent pieces that
// continue one another are one piece. It matters beyond compactness, because [`ordered_array_plan`]
// accepts only pieces that keep their base order, and two piece lists that differ in gratuitous
// merging derive different plans.
//
// `tracker.rs`'s array drafts are made of this: a draft's piece list, the element reads each piece maps
// to, and the splice plan a commit emits.
//
// `PieceLocation`, `normalize` and `Piece::singleton` are the original's vocabulary that the tracker's
// first cut does not need yet (location caching and the treap's split/join). They stay, tested, rather
// than be re-derived by the next slice; the allow keeps them from reading as dead weight in a build log.

#![allow(dead_code)]

/// `step` of a piece that walks its source forwards.
pub(crate) const FORWARD: i64 = 1;

/// `step` of a piece that walks its source backwards (a reversal or a sort).
pub(crate) const BACKWARD: i64 = -1;

/// Where a piece's elements come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PieceKind {
    /// The base array.
    Base,
    /// The `source`-th insert of this overlay.
    Insert(usize),
}

/// One run of logical positions, each holding `source[start + step * offset]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Piece {
    /// Where the elements come from.
    pub(crate) kind: PieceKind,
    /// The source index of the first element.
    pub(crate) start: i64,
    /// How many elements the piece holds; always at least one.
    pub(crate) length: i64,
    /// `1` forwards, `-1` backwards.
    pub(crate) step: i64,
}

impl Piece {
    /// One element of a source.
    pub(crate) fn singleton(kind: PieceKind, start: i64) -> Piece {
        Piece {
            kind,
            start,
            length: 1,
            step: FORWARD,
        }
    }

    /// The source index of the piece's last element.
    pub(crate) fn last(&self) -> i64 {
        self.start + self.step * (self.length - 1)
    }

    /// The source index one past the piece's last element, walking its step: the next start.
    pub(crate) fn next_start(&self) -> i64 {
        self.start + self.step * self.length
    }

    /// Whether `index` is one of this piece's source indexes.
    fn contains(&self, index: i64) -> bool {
        let offset = (index - self.start) * self.step;
        offset >= 0 && offset < self.length
    }
}

/// One run of consecutive logical positions: the piece and where it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PieceLocation {
    /// The piece's position in the piece list.
    pub(crate) piece: usize,
    /// The logical index its first element holds.
    pub(crate) logical_start: i64,
    /// Its smallest source index.
    pub(crate) minimum: i64,
    /// Its largest source index.
    pub(crate) maximum: i64,
}

/// The logical length of a piece list.
pub(crate) fn length(pieces: &[Piece]) -> i64 {
    pieces.iter().map(|piece| piece.length).sum()
}

/// The piece holding logical index `index`, with the offset into that piece.
pub(crate) fn locate(pieces: &[Piece], index: i64) -> Option<(usize, i64)> {
    let mut at = index;
    for (position, piece) in pieces.iter().enumerate() {
        if at < piece.length {
            return Some((position, at));
        }
        at -= piece.length;
    }
    None
}

/// The piece list split at logical index `index`, the index's element going right.
pub(crate) fn split_at(pieces: &[Piece], index: i64) -> (Vec<Piece>, Vec<Piece>) {
    let mut left = Vec::new();
    let mut right = Vec::new();
    let mut at = index;
    for piece in pieces {
        if at >= piece.length {
            left.push(*piece);
            at -= piece.length;
            continue;
        }
        if at <= 0 {
            right.push(*piece);
            continue;
        }
        left.push(Piece {
            length: at,
            ..*piece
        });
        right.push(Piece {
            start: piece.start + piece.step * at,
            length: piece.length - at,
            ..*piece
        });
        at = 0;
    }
    (left, right)
}

/// `left` and `right` as one piece, when they continue one another.
fn merge(left: Piece, right: Piece) -> Option<Piece> {
    if left.kind != right.kind {
        return None;
    }
    if left.length == 1 && right.length == 1 {
        let step = right.start - left.start;
        if step == FORWARD || step == BACKWARD {
            return Some(Piece {
                kind: left.kind,
                start: left.start,
                length: 2,
                step,
            });
        }
    }
    if left.step == right.step && left.next_start() == right.start {
        return Some(Piece {
            length: left.length + right.length,
            ..left
        });
    }
    None
}

/// Merges every adjacent pair of pieces that continue one another, to a fixed point.
pub(crate) fn normalize(pieces: &mut Vec<Piece>) {
    let mut index = 1;
    while index < pieces.len() {
        match merge(pieces[index - 1], pieces[index]) {
            Some(merged) => {
                pieces[index - 1] = merged;
                pieces.remove(index);
            }
            None => index += 1,
        }
    }
}

/// Appends `piece` to `pieces`, merging it into the last piece when they continue one another.
pub(crate) fn append(pieces: &mut Vec<Piece>, piece: Piece) {
    if let Some(previous) = pieces.last_mut() {
        if let Some(merged) = merge(*previous, piece) {
            *previous = merged;
            return;
        }
    }
    pieces.push(piece);
}

/// Splices `inserted` into `pieces` in place of the `remove` positions at `index`.
///
/// The one fast path is the common append: when the tail piece is an insert whose source ends where
/// the new pieces begin, its source grows and its length follows, so an appended run costs one push
/// rather than a split, a rebuild and a merge.
pub(crate) fn replace_range(
    pieces: &mut Vec<Piece>,
    sources: &mut [Vec<dpi_schema::Value>],
    index: i64,
    remove: i64,
    inserted: Vec<Piece>,
) {
    if remove == 0 && inserted.is_empty() {
        return;
    }
    if remove == 0 && index == length(pieces) && inserted.len() == 1 {
        if let Some(tail) = pieces.last().copied() {
            let addition = inserted[0];
            if let (PieceKind::Insert(tail_source), PieceKind::Insert(addition_source)) =
                (tail.kind, addition.kind)
            {
                if tail.step == FORWARD
                    && tail.next_start() == sources[tail_source].len() as i64
                    && addition_source < sources.len()
                {
                    let additions: Vec<dpi_schema::Value> = (0..addition.length)
                        .map(|offset| {
                            let at = (addition.start + addition.step * offset) as usize;
                            sources[addition_source][at].clone()
                        })
                        .collect();
                    sources[tail_source].extend(additions);
                    let last = pieces.len() - 1;
                    pieces[last].length += addition.length;
                    return;
                }
            }
        }
    }
    let (left, rest) = split_at(pieces, index);
    let (_, right) = split_at(&rest, remove);
    let mut result = left;
    for piece in inserted {
        append(&mut result, piece);
    }
    for piece in right {
        append(&mut result, piece);
    }
    *pieces = result;
}

/// One splice plan: what to remove, whether the retained base elements move, and what to insert.
///
/// The runs are in the order the applier must take them: removals from the end backwards, so an
/// earlier removal does not shift the indices of the ones after it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ArrayPlan {
    /// `(start, length)` removals, highest start first.
    pub(crate) remove_runs: Vec<(i64, i64)>,
    /// The permutation when retained base elements moved: `new[i] = old[permutation[i]]`.
    pub(crate) permutation: Option<Vec<u64>>,
    /// `(logical index, first piece, end piece)` runs of insert pieces.
    pub(crate) insert_runs: Vec<(i64, usize, usize)>,
}

/// The plan for `pieces`, from their shape alone where the base elements kept their order.
pub(crate) fn plan(base_length: i64, pieces: &[Piece]) -> ArrayPlan {
    ordered_plan(base_length, pieces).unwrap_or_else(|| element_plan(base_length, pieces))
}

/// The plan when the retained base elements keep their order, the common case of inserts and removals:
/// computed from the pieces alone, so appending to a long array costs no walk over its elements.
/// `None` when base elements moved.
fn ordered_plan(base_length: i64, pieces: &[Piece]) -> Option<ArrayPlan> {
    // Retained base ranges in piece order, `(first, last)` each; ordered means strictly ascending
    // without overlap.
    let mut ranges: Vec<(i64, i64)> = Vec::new();
    for piece in pieces {
        if piece.kind != PieceKind::Base {
            continue;
        }
        if piece.step != FORWARD && piece.length > 1 {
            return None;
        }
        if let Some((_, last)) = ranges.last() {
            if piece.start <= *last {
                return None;
            }
        }
        ranges.push((piece.start, piece.start + piece.length - 1));
    }
    let remove_runs = remove_runs_of(base_length, &ranges);
    Some(ArrayPlan {
        remove_runs,
        permutation: None,
        insert_runs: insert_runs_of(pieces),
    })
}

/// The plan from a walk over every base element, for pieces that moved base elements.
fn element_plan(base_length: i64, pieces: &[Piece]) -> ArrayPlan {
    let mut retained = vec![false; base_length.max(0) as usize];
    let mut target_base: Vec<i64> = Vec::new();
    for piece in pieces {
        if piece.kind != PieceKind::Base {
            continue;
        }
        for offset in 0..piece.length {
            let index = piece.start + piece.step * offset;
            retained[index as usize] = true;
            target_base.push(index);
        }
    }
    let mut remove_runs: Vec<(i64, i64)> = Vec::new();
    let mut end = base_length;
    while end > 0 {
        if retained[(end - 1) as usize] {
            end -= 1;
            continue;
        }
        let mut start = end - 1;
        while start > 0 && !retained[(start - 1) as usize] {
            start -= 1;
        }
        remove_runs.push((start, end - start));
        end = start;
    }
    let retained_base: Vec<i64> = (0..base_length)
        .filter(|index| retained[*index as usize])
        .collect();
    let mut permutation = None;
    if target_base != retained_base {
        let mut positions = std::collections::HashMap::new();
        for (position, value) in retained_base.iter().enumerate() {
            positions.insert(*value, position as u64);
        }
        permutation = Some(
            target_base
                .iter()
                .map(|value| positions[value])
                .collect::<Vec<u64>>(),
        );
    }
    ArrayPlan {
        remove_runs,
        permutation,
        insert_runs: insert_runs_of(pieces),
    }
}

/// The runs of `ranges` not retained, from the end backwards.
fn remove_runs_of(base_length: i64, ranges: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut runs = Vec::new();
    let mut end = base_length;
    for (first, last) in ranges.iter().rev() {
        let start = last + 1;
        if end > start {
            runs.push((start, end - start));
        }
        end = *first;
    }
    if end > 0 {
        runs.push((0, end));
    }
    runs
}

/// Runs of consecutive insert pieces as `(logical index, first piece, end piece)`.
fn insert_runs_of(pieces: &[Piece]) -> Vec<(i64, usize, usize)> {
    let mut runs = Vec::new();
    let mut logical = 0;
    let mut at = 0;
    while at < pieces.len() {
        if pieces[at].kind == PieceKind::Base {
            logical += pieces[at].length;
            at += 1;
            continue;
        }
        let start = at;
        let mut inserted = 0;
        while at < pieces.len() && pieces[at].kind != PieceKind::Base {
            inserted += pieces[at].length;
            at += 1;
        }
        runs.push((logical, start, at));
        logical += inserted;
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(kind: PieceKind, start: i64, length: i64, step: i64) -> Piece {
        Piece {
            kind,
            start,
            length,
            step,
        }
    }

    #[test]
    fn a_piece_list_splits_inside_a_piece_and_normalizes_back() {
        let pieces = vec![piece(PieceKind::Base, 0, 4, FORWARD)];
        let (left, right) = split_at(&pieces, 2);
        assert_eq!(left, vec![piece(PieceKind::Base, 0, 2, FORWARD)]);
        assert_eq!(right, vec![piece(PieceKind::Base, 2, 2, FORWARD)]);
        let mut joined = left;
        joined.extend(right);
        normalize(&mut joined);
        assert_eq!(joined, pieces);
    }

    #[test]
    fn a_backwards_piece_normalizes_and_a_gap_between_them_does_not() {
        let mut pieces = vec![
            piece(PieceKind::Base, 3, 1, FORWARD),
            piece(PieceKind::Base, 2, 1, FORWARD),
            piece(PieceKind::Base, 1, 1, FORWARD),
        ];
        normalize(&mut pieces);
        assert_eq!(
            pieces,
            vec![
                piece(PieceKind::Base, 3, 2, BACKWARD),
                piece(PieceKind::Base, 1, 1, FORWARD)
            ]
        );
        let mut gapped = vec![
            piece(PieceKind::Base, 0, 1, FORWARD),
            piece(PieceKind::Base, 2, 1, FORWARD),
        ];
        normalize(&mut gapped);
        assert_eq!(gapped.len(), 2);
    }

    #[test]
    fn an_append_to_the_tail_grows_its_insert_source() {
        let mut sources = vec![vec![
            dpi_schema::Value::number(1.0),
            dpi_schema::Value::number(2.0),
        ]];
        let mut pieces = vec![piece(PieceKind::Insert(0), 0, 2, FORWARD)];
        sources.push(vec![dpi_schema::Value::number(3.0)]);
        replace_range(
            &mut pieces,
            &mut sources,
            2,
            0,
            vec![piece(PieceKind::Insert(1), 0, 1, FORWARD)],
        );
        // The tail's source grew and the piece with it, so the new element is the same run.
        assert_eq!(sources[0].len(), 3);
        assert_eq!(pieces, vec![piece(PieceKind::Insert(0), 0, 3, FORWARD)]);
    }

    #[test]
    fn an_ordered_plan_removes_from_the_end_backwards() {
        // Base 0..6 keeping 0, 2, 4 and 5: two separate removals, so the order between them shows.
        // Removing 3 before 1 would shift it, hence the later run is emitted first.
        let pieces = vec![
            piece(PieceKind::Base, 0, 1, FORWARD),
            piece(PieceKind::Base, 2, 1, FORWARD),
            piece(PieceKind::Base, 4, 2, FORWARD),
        ];
        let plan = plan(6, &pieces);
        assert_eq!(plan.remove_runs, vec![(3, 1), (1, 1)]);
        assert_eq!(plan.permutation, None);
        assert!(plan.insert_runs.is_empty());
    }

    #[test]
    fn a_moved_base_element_derives_a_permutation() {
        let pieces = vec![
            piece(PieceKind::Base, 1, 1, FORWARD),
            piece(PieceKind::Base, 0, 1, FORWARD),
        ];
        let plan = plan(2, &pieces);
        assert!(plan.remove_runs.is_empty());
        // new[0] is old[1], new[1] is old[0].
        assert_eq!(plan.permutation, Some(vec![1, 0]));
    }

    #[test]
    fn an_insert_run_names_its_logical_position_and_piece_span() {
        let pieces = vec![
            piece(PieceKind::Base, 0, 1, FORWARD),
            piece(PieceKind::Insert(0), 0, 2, FORWARD),
            piece(PieceKind::Base, 1, 1, FORWARD),
        ];
        let plan = plan(2, &pieces);
        assert_eq!(plan.insert_runs, vec![(1, 1, 2)]);
        assert_eq!(plan.remove_runs, Vec::new());
    }

    #[test]
    fn locate_finds_the_piece_and_the_offset() {
        let pieces = vec![
            piece(PieceKind::Base, 0, 2, FORWARD),
            piece(PieceKind::Insert(0), 5, 3, BACKWARD),
        ];
        assert_eq!(locate(&pieces, 1), Some((0, 1)));
        assert_eq!(locate(&pieces, 3), Some((1, 1)));
        assert_eq!(locate(&pieces, 5), None);
        // A backwards piece reads its elements from its last source index down.
        assert_eq!(pieces[1].last(), 3);
    }
}
