// Small editing state: the Emacs-style kill ring and the undo stack.
//
// Ported from kill-ring.ts and undo-stack.ts. Both are plain state holders with no rendering, kept
// together because they are the two halves of the editor's history model and neither is large
// enough to justify a file of its own.

/// A ring of killed text, for yank and yank-pop.
///
/// Consecutive kills accumulate into one entry, which is what makes killing several words in a row
/// produce a single yankable string.
#[derive(Debug, Default)]
pub struct KillRing {
    ring: Vec<String>,
}

/// How a kill joins the previous one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillDirection {
    /// The kill was a backward deletion, so the new text goes before the previous kill.
    Backward,
    /// The kill was a forward deletion, so the new text goes after it.
    Forward,
}

impl KillRing {
    /// An empty kill ring.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add killed text.
    ///
    /// With `accumulate`, the text joins the most recent entry instead of starting a new one.
    /// Empty text is ignored so a no-op delete does not create an empty entry.
    pub fn push(&mut self, text: &str, direction: KillDirection, accumulate: bool) {
        if text.is_empty() {
            return;
        }
        if accumulate {
            if let Some(last) = self.ring.pop() {
                self.ring.push(match direction {
                    KillDirection::Backward => format!("{text}{last}"),
                    KillDirection::Forward => format!("{last}{text}"),
                });
                return;
            }
        }
        self.ring.push(text.to_string());
    }

    /// The most recent entry, without removing it.
    pub fn peek(&self) -> Option<&str> {
        self.ring.last().map(String::as_str)
    }

    /// Move the newest entry to the front, for yank-pop cycling.
    pub fn rotate(&mut self) {
        if self.ring.len() > 1 {
            let last = self.ring.pop().expect("length checked");
            self.ring.insert(0, last);
        }
    }

    /// The number of entries.
    pub fn len(&self) -> usize {
        self.ring.len()
    }

    /// Whether the ring holds no entries.
    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }
}

/// An undo stack of cloned state snapshots.
///
/// The original clones on push with `structuredClone`; here the state type supplies the clone.
/// Popped snapshots are returned as they are, since they were already detached when pushed.
#[derive(Debug)]
pub struct UndoStack<S> {
    stack: Vec<S>,
}

impl<S> Default for UndoStack<S> {
    fn default() -> Self {
        Self { stack: Vec::new() }
    }
}

impl<S: Clone> UndoStack<S> {
    /// An empty stack.
    pub fn new() -> Self {
        Self::default()
    }

    /// Push a clone of the given snapshot.
    pub fn push(&mut self, state: &S) {
        self.stack.push(state.clone());
    }

    /// Pop the most recent snapshot.
    pub fn pop(&mut self) -> Option<S> {
        self.stack.pop()
    }

    /// Remove every snapshot.
    pub fn clear(&mut self) {
        self.stack.clear();
    }

    /// The number of snapshots.
    pub fn len(&self) -> usize {
        self.stack.len()
    }

    /// Whether the stack is empty.
    pub fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kill_ring_ignores_empty_text() {
        let mut ring = KillRing::new();
        ring.push("", KillDirection::Forward, false);
        assert!(ring.is_empty());
    }

    #[test]
    fn kill_ring_accumulates_backward_then_forward() {
        let mut ring = KillRing::new();
        ring.push("world", KillDirection::Backward, false);
        ring.push("hello ", KillDirection::Backward, true);
        assert_eq!(ring.peek(), Some("hello world"));

        let mut ring = KillRing::new();
        ring.push("hello ", KillDirection::Forward, false);
        ring.push("world", KillDirection::Forward, true);
        assert_eq!(ring.peek(), Some("hello world"));
    }

    #[test]
    fn kill_ring_rotate_cycles_the_newest_to_the_front() {
        let mut ring = KillRing::new();
        ring.push("a", KillDirection::Forward, false);
        ring.push("b", KillDirection::Forward, false);
        ring.push("c", KillDirection::Forward, false);
        assert_eq!(ring.peek(), Some("c"));
        ring.rotate();
        assert_eq!(ring.peek(), Some("b"), "the oldest becomes newest");
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn undo_stack_clones_on_push_and_detaches_on_pop() {
        let mut stack = UndoStack::new();
        let mut state = vec![1, 2, 3];
        stack.push(&state);
        // Mutating the source after pushing must not affect the snapshot.
        state.push(4);
        assert_eq!(stack.pop(), Some(vec![1, 2, 3]));
        assert!(stack.is_empty());
    }
}
