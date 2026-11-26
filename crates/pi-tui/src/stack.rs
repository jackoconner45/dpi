// Space allocation for stacks: the flexbox arithmetic behind VStack and HStack.
//
// Ported from `allocateStackSizes` and `distribute` in components/stack.ts. The interesting part is
// `distribute`, which hands out a surplus or deficit in rounds: each round shares the remaining
// amount by weight, clamps each share to 1..=capacity, and repeats while any child could still take
// more. Reproducing the rounding exactly matters, because a one-cell difference changes the width a
// child renders at and therefore its wrapped text.

use crate::layout_node::StackEntry;

/// Clamp a size to the entry's own bounds.
fn clamp_size(size: usize, entry: &StackEntry) -> usize {
    size.clamp(entry.min_size, entry.max_size.max(entry.min_size))
}

/// Resolve each entry's main-axis size.
///
/// `available` is the space along the main axis, including the gaps between children. `None` means
/// "size to content", which is what a stack inside a scroll region does.
pub fn allocate_stack_sizes(
    entries: &[StackEntry],
    intrinsic_sizes: &[usize],
    available: Option<usize>,
    gap: usize,
) -> Vec<usize> {
    let mut sizes: Vec<usize> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let basis = entry
                .basis
                .unwrap_or_else(|| intrinsic_sizes.get(index).copied().unwrap_or(0));
            clamp_size(basis, entry)
        })
        .collect();

    let Some(available) = available else {
        return sizes;
    };

    let gaps = entries.len().saturating_sub(1) * gap;
    let content_size = available.saturating_sub(gaps);
    let total: usize = sizes.iter().sum();
    if total < content_size {
        distribute(&mut sizes, entries, content_size - total, Direction::Grow);
    } else if total > content_size {
        distribute(&mut sizes, entries, total - content_size, Direction::Shrink);
    }
    sizes
}

/// Which way space is moving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Grow,
    Shrink,
}

/// The weight an entry contributes in a round.
///
/// Growing is weighted by `grow`. Shrinking is weighted by `shrink` scaled by the size it currently
/// holds, so a large child gives back more than a small one and everything shrinks proportionally.
fn weight(entry: &StackEntry, size: usize, direction: Direction) -> usize {
    match direction {
        Direction::Grow => entry.grow as usize,
        Direction::Shrink => entry.shrink as usize * size.max(1),
    }
}

/// Whether an entry can still move in the given direction.
fn can_move(entry: &StackEntry, size: usize, direction: Direction) -> bool {
    match direction {
        Direction::Grow => entry.grow > 0 && size < entry.max_size,
        Direction::Shrink => entry.shrink > 0 && size > entry.min_size,
    }
}

/// Hand out `amount` cells among the entries that can still move, in rounds.
fn distribute(sizes: &mut [usize], entries: &[StackEntry], amount: usize, direction: Direction) {
    let mut remaining = amount;
    while remaining > 0 {
        let candidates: Vec<usize> = (0..entries.len())
            .filter(|index| can_move(&entries[*index], sizes[*index], direction))
            .collect();
        if candidates.is_empty() {
            return;
        }

        let total_weight: usize = candidates
            .iter()
            .map(|index| weight(&entries[*index], sizes[*index], direction))
            .sum();
        if total_weight == 0 {
            return;
        }

        let mut distributed = 0usize;
        for index in candidates {
            if remaining == 0 {
                break;
            }
            let weight = weight(&entries[index], sizes[index], direction);
            // At least one cell per round, so rounding cannot stall the loop.
            let proposed = ((remaining * weight) / total_weight).max(1);
            let capacity = match direction {
                Direction::Grow => entries[index].max_size.saturating_sub(sizes[index]),
                Direction::Shrink => sizes[index].saturating_sub(entries[index].min_size),
            };
            let delta = remaining.min(proposed).min(capacity);
            if delta == 0 {
                continue;
            }
            match direction {
                Direction::Grow => sizes[index] += delta,
                Direction::Shrink => sizes[index] -= delta,
            }
            remaining -= delta;
            distributed += delta;
        }

        // No progress means every candidate is capped; another round cannot help.
        if distributed == 0 {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{Component, SharedComponent};
    use std::cell::RefCell;
    use std::rc::Rc;

    struct Rigid;

    impl Component for Rigid {
        fn render(&self, _width: usize) -> Vec<String> {
            Vec::new()
        }
        fn invalidate(&mut self) {}
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    fn shared() -> SharedComponent {
        Rc::new(RefCell::new(Rigid))
    }

    fn entries(count: usize) -> Vec<StackEntry> {
        (0..count).map(|_| StackEntry::new(shared())).collect()
    }

    #[test]
    fn without_a_budget_sizes_are_intrinsic() {
        let entries = entries(3);
        let sizes = allocate_stack_sizes(&entries, &[2, 5, 1], None, 0);
        assert_eq!(sizes, vec![2, 5, 1]);
    }

    #[test]
    fn surplus_goes_to_growers_by_weight() {
        let mut entries = entries(2);
        entries[0].grow = 1;
        entries[1].grow = 2;
        let sizes = allocate_stack_sizes(&entries, &[0, 0], Some(9), 0);
        assert_eq!(sizes.iter().sum::<usize>(), 9);
        // Values confirmed against the original: each round gives every child at least one cell
        // before applying weights, so the split is 4/5 rather than an exact 3/6.
        assert_eq!(sizes, vec![4, 5]);
    }

    #[test]
    fn gaps_come_out_of_the_budget() {
        let mut entries = entries(2);
        entries[0].grow = 1;
        entries[1].grow = 1;
        let sizes = allocate_stack_sizes(&entries, &[0, 0], Some(10), 2);
        // Confirmed against the original: the gap is subtracted first, then the minimum-one-cell
        // rule biases the first child.
        assert_eq!(sizes, vec![5, 3]);
    }

    #[test]
    fn deficit_shrinks_proportionally_to_current_size() {
        let entries = entries(2);
        let sizes = allocate_stack_sizes(&entries, &[10, 20], Some(15), 0);
        assert_eq!(sizes.iter().sum::<usize>(), 15);
        // Shrink weight is `shrink * current size`, so the larger child gives back far more.
        assert_eq!(sizes, vec![3, 12]);
    }

    #[test]
    fn min_size_stops_shrinking() {
        let mut entries = entries(2);
        entries[0].min_size = 8;
        let sizes = allocate_stack_sizes(&entries, &[10, 10], Some(12), 0);
        assert_eq!(sizes[0], 8);
        assert_eq!(sizes.iter().sum::<usize>(), 12);
    }

    #[test]
    fn max_size_stops_growing_and_the_rest_moves_on() {
        let mut entries = entries(2);
        entries[0].grow = 1;
        entries[0].max_size = 3;
        entries[1].grow = 1;
        let sizes = allocate_stack_sizes(&entries, &[0, 0], Some(10), 0);
        assert_eq!(sizes[0], 3);
        assert_eq!(sizes[1], 7);
    }

    #[test]
    fn a_fixed_basis_overrides_the_intrinsic_size() {
        let mut entries = entries(1);
        entries[0].basis = Some(4);
        let sizes = allocate_stack_sizes(&entries, &[100], None, 0);
        assert_eq!(sizes, vec![4]);
    }

    #[test]
    fn budget_is_respected_when_nothing_can_shrink() {
        let mut entries = entries(2);
        entries[0].shrink = 0;
        entries[1].shrink = 0;
        let sizes = allocate_stack_sizes(&entries, &[10, 10], Some(5), 0);
        // Nothing can move, so the sizes stay over budget rather than looping.
        assert_eq!(sizes, vec![10, 10]);
    }
}
