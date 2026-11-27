// Residency of keyed documents: which keys are idle, and the eviction of a persisted one nobody pinned
// and nobody read or wrote for the retention. One idle structure per object, Durable's
// (`Session.#touchDocument`): entries in the order they were last used, a touch moving one to the back
// at most once per granule (O(1) per touch, no timer per key).
//
// The original is `src/documents/residency.ts`, which arms one `setTimeout` for the oldest entry's
// deadline. This crate has no timers (see `docs/PLAN.md` and `watch.rs`: the port exposes deadlines
// and the host drives the clock), so a residency here is a *value* the host asks two questions of:
//
// * [`Residency::due_at`] is the deadline to arm a timer for;
// * [`Residency::sweep`] is what that timer runs, given the clock the host reads.
//
// Nothing creates idle entries yet: only a persisted keyed document is ever idle, and the documents
// layer refuses a persisted definition until the store is ported.

/// How long an unpinned persisted keyed document stays in memory after its last read or write.
pub const RETENTION_MS: u64 = 10 * 60_000;

/// A touch moves an entry at most once per granule: a tenth of the retention, up to 1 s (Durable's
/// rule).
pub const GRANULE_MS: u64 = if RETENTION_MS / 10 < 1_000 {
    RETENTION_MS / 10
} else {
    1_000
};

/// The idle persisted keyed documents of one object, oldest first.
#[derive(Default)]
pub struct Residency {
    /// `(key, when it was last touched)`, oldest first.
    idle: Vec<(String, u64)>,
    /// The instant a sweep was asked for, or `None` when none is armed.
    due: Option<u64>,
    ended: bool,
}

impl Residency {
    /// Nothing idle.
    pub fn new() -> Residency {
        Residency::default()
    }

    /// A use of the unpinned document `key` at `now`: it becomes the newest idle one (at most once per
    /// granule), and a sweep becomes due for the oldest entry.
    pub fn touch(&mut self, key: &str, now: u64) {
        if self.ended {
            return;
        }
        if let Some(position) = self.idle.iter().position(|(entry, _)| entry == key) {
            let since = self.idle[position].1;
            // A hot document moves at most once per granule: it may then leave up to a granule early.
            if now.saturating_sub(since) < GRANULE_MS {
                return;
            }
            let entry = self.idle.remove(position);
            self.idle.push((entry.0, now));
        } else {
            self.idle.push((key.to_string(), now));
        }
        self.arm(now);
    }

    /// `key` is pinned or left memory: it is no longer idle.
    pub fn forget(&mut self, key: &str) {
        self.idle.retain(|(entry, _)| entry != key);
        if self.idle.is_empty() {
            self.due = None;
        }
    }

    /// The object ended: nothing is evicted any more.
    pub fn end(&mut self) {
        self.ended = true;
        self.idle.clear();
        self.due = None;
    }

    /// Whether the object ended.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// The deadline the host arms its timer for: the oldest idle entry's retention end.
    ///
    /// `None` when nothing is idle. The value stays until a sweep runs, so a timer that fires early
    /// finds the same deadline and sweeps nothing.
    pub fn due_at(&self) -> Option<u64> {
        self.due
    }

    /// Evicts the documents whose retention passed by `now`, oldest first, and arms the next deadline.
    ///
    /// Returns their keys: the caller drops them from memory. A sweep that runs early returns none and
    /// keeps the deadline it was armed for.
    pub fn sweep(&mut self, now: u64) -> Vec<String> {
        if self.ended {
            return Vec::new();
        }
        let mut evicted = Vec::new();
        while let Some((key, since)) = self.idle.first() {
            // Each entry expires at its own touch plus the retention: an early sweep evicts nothing,
            // and a later entry is not caught by the deadline armed for an older one.
            if now < since + RETENTION_MS {
                break;
            }
            evicted.push(key.clone());
            self.idle.remove(0);
        }
        if let Some((_, since)) = self.idle.first() {
            self.due = Some(since + RETENTION_MS);
        } else {
            self.due = None;
        }
        evicted
    }

    /// Arms the deadline for the oldest entry, if none is armed.
    fn arm(&mut self, _now: u64) {
        if self.due.is_none() {
            if let Some((_, since)) = self.idle.first() {
                self.due = Some(since + RETENTION_MS);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_touch_arms_the_oldest_entries_deadline() {
        let mut residency = Residency::new();
        assert_eq!(residency.due_at(), None);
        residency.touch("a", 1_000);
        assert_eq!(residency.due_at(), Some(1_000 + RETENTION_MS));
        // A later entry does not move the deadline: the oldest is what the timer waits for.
        residency.touch("b", 2_000);
        assert_eq!(residency.due_at(), Some(1_000 + RETENTION_MS));
    }

    #[test]
    fn a_sweep_evicts_what_passed_the_retention_and_keeps_the_rest() {
        let mut residency = Residency::new();
        residency.touch("a", 0);
        residency.touch("b", 5_000);
        // A sweep before the retention of `a` evicts nothing.
        assert!(residency.sweep(RETENTION_MS - 1).is_empty());
        assert_eq!(residency.due_at(), Some(RETENTION_MS));
        // At `a`'s retention only `a` goes; `b`'s deadline becomes the armed one.
        assert_eq!(residency.sweep(RETENTION_MS), vec!["a".to_string()]);
        assert_eq!(residency.due_at(), Some(5_000 + RETENTION_MS));
        assert_eq!(residency.sweep(RETENTION_MS + 5_000), vec!["b".to_string()]);
        assert_eq!(residency.due_at(), None);
    }

    #[test]
    fn a_hot_entry_moves_to_the_back_at_most_once_per_granule() {
        let mut residency = Residency::new();
        residency.touch("a", 0);
        residency.touch("a", GRANULE_MS - 1);
        // Not moved: it would leave up to a granule early.
        assert_eq!(residency.due_at(), Some(RETENTION_MS));
        // A touch after the granule moves it, so its retention starts again.
        residency.touch("a", GRANULE_MS);
        assert_eq!(residency.sweep(RETENTION_MS - 1), Vec::<String>::new());
        assert_eq!(residency.sweep(GRANULE_MS + RETENTION_MS).len(), 1);
    }

    #[test]
    fn forgetting_an_entry_keeps_the_others_and_an_ended_residency_evicts_nothing() {
        let mut residency = Residency::new();
        residency.touch("a", 0);
        residency.touch("b", 10);
        // Forgetting keeps the deadline already armed: the sweep still runs, evicts nothing, and arms
        // the next one.
        residency.forget("a");
        assert_eq!(residency.due_at(), Some(RETENTION_MS));
        assert!(residency.sweep(RETENTION_MS).is_empty());
        assert_eq!(residency.due_at(), Some(10 + RETENTION_MS));
        assert_eq!(residency.sweep(10 + RETENTION_MS), vec!["b".to_string()]);
        assert_eq!(residency.due_at(), None);
        residency.touch("c", 0);
        residency.end();
        assert!(residency.ended());
        assert!(residency.sweep(u64::MAX).is_empty());
        assert_eq!(residency.due_at(), None);
        // A touch after the end does nothing.
        residency.touch("d", 0);
        assert_eq!(residency.due_at(), None);
    }
}
