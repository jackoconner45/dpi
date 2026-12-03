// A source's dependents: the derives reading it, and whoever else is marked by its changes.
//
// The original is `src/state/dependents.ts` (design §12). Most sources have none or one dependent,
// which is why this keeps no list for the first: `only` is the single dependent until a second
// arrives, and only then is a list made ("a set of one costs 184 B, and every source of every object
// had one").
//
// ## Why interior mutability
//
// A dependent may add, remove or clear dependents *while it is told*: a derive that stops detaches
// itself, and that runs inside the mark. JavaScript's `Set` iteration tolerates exactly that, and the
// rule this port must keep is "whoever a `Set`'s iteration would tell, in its order". A Rust
// `&mut self` loop cannot re-read the list between callbacks while a callback holds the source, so the
// storage sits behind a [`RefCell`] and the loop takes a short borrow per step, never across a tell.
//
// ## What a `Set` iteration tells
//
// * entries in insertion order;
// * an entry added during the tell is told too, at the end;
// * an entry removed before it was reached is skipped, and entries after it do not shift forward
//   (`delete` leaves a tombstone while a tell runs);
// * an entry removed and added again is one new entry, told again at the end;
// * `clear` during the tell ends it (every entry becomes a tombstone).
//
// Tombstones are compacted as soon as no tell runs, so a source that churns dependents does not grow;
// a list of one collapses back to the single slot, which is the state the original keeps for a source
// with one dependent.

use std::cell::RefCell;
use std::rc::Rc;

/// What reads a source and is marked by its changes: a derive, a registry table, an admission.
pub trait Dependent {
    /// The source changed in the current batch: flags only, no compute.
    fn invalidate(&self);
    /// A source's document was retired in the current batch (rule 21); `visited` keeps a diamond of
    /// dependents walked once.
    fn source_retired(&self, visited: &mut Visited);
}

/// The dependents one retirement was already carried to, by identity (a `Set<Dependent>`).
///
/// A derive that reads two of a retired source's documents (or two derives reading one another) is
/// told once, so a diamond is walked in its size, not once per path. Identity is the `Rc`'s address,
/// which is what a JavaScript `Set` keys by.
#[derive(Default)]
pub struct Visited {
    seen: Vec<*const ()>,
}

impl Visited {
    /// An empty set.
    pub fn new() -> Visited {
        Visited::default()
    }

    /// Whether `dependent` was visited already.
    pub fn has(&self, dependent: &Rc<dyn Dependent>) -> bool {
        self.seen.contains(&identity(dependent))
    }

    /// Records `dependent`; returns whether it was new.
    pub fn insert(&mut self, dependent: &Rc<dyn Dependent>) -> bool {
        let at = identity(dependent);
        if self.seen.contains(&at) {
            return false;
        }
        self.seen.push(at);
        true
    }

    /// How many dependents it holds.
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Whether it holds none.
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

/// The mutable half of [`Dependents`]. Behind the cell the tell loop re-borrows.
#[derive(Default)]
struct Storage {
    /// The only dependent, while there is one.
    only: Option<Rc<dyn Dependent>>,
    /// Counts the dependents that became the only one: tells an entry from a later one of the same
    /// dependent.
    entry: u64,
    /// Every dependent, from the second one on; kept once made. `None` is a tombstone.
    several: Option<Vec<Option<Rc<dyn Dependent>>>>,
    /// How many tells run now: a removal tombstones instead of compacting.
    telling: usize,
}

/// What reads one source, in the order added; told by its changes, each removing itself when it stops.
#[derive(Default)]
pub struct Dependents {
    storage: RefCell<Storage>,
}

impl Dependents {
    /// No dependents.
    pub fn new() -> Dependents {
        Dependents::default()
    }

    /// How many there are.
    pub fn size(&self) -> usize {
        let storage = self.storage.borrow();
        match &storage.several {
            Some(several) => several.iter().flatten().count(),
            None => usize::from(storage.only.is_some()),
        }
    }

    /// Adds `dependent` (once, however often it is added).
    pub fn add(&self, dependent: &Rc<dyn Dependent>) {
        let mut storage = self.storage.borrow_mut();
        if let Some(several) = &mut storage.several {
            if !several
                .iter()
                .flatten()
                .any(|entry| identity(entry) == identity(dependent))
            {
                several.push(Some(Rc::clone(dependent)));
            }
            return;
        }
        match &storage.only {
            None => {
                storage.only = Some(Rc::clone(dependent));
                storage.entry += 1;
            }
            Some(only) if identity(only) != identity(dependent) => {
                let first = Rc::clone(only);
                storage.several = Some(vec![Some(first), Some(Rc::clone(dependent))]);
            }
            Some(_) => {}
        }
    }

    /// Removes `dependent`, if it is one.
    pub fn delete(&self, dependent: &Rc<dyn Dependent>) {
        let mut storage = self.storage.borrow_mut();
        let telling = storage.telling > 0;
        if let Some(several) = &mut storage.several {
            let found = several.iter().position(|entry| {
                entry
                    .as_ref()
                    .is_some_and(|held| identity(held) == identity(dependent))
            });
            if let Some(at) = found {
                if telling {
                    several[at] = None;
                } else {
                    several.remove(at);
                }
            }
        }
        if storage
            .only
            .as_ref()
            .is_some_and(|only| identity(only) == identity(dependent))
        {
            storage.only = None;
        }
        // A list that is down to one collapses back to the single slot, which is the state `add`
        // starts from. While a tell is in flight the list keeps its length (the visit is index-based
        // and a removed entry stays as `None` until it finishes), so the collapse waits for the end.
        if !telling {
            let remaining = storage
                .several
                .as_ref()
                .map(|several| several.iter().flatten().count());
            if remaining == Some(1) {
                if let Some(several) = storage.several.take() {
                    storage.only = several.into_iter().flatten().next();
                }
            } else if remaining == Some(0) {
                storage.several = None;
            }
        }
    }

    /// Removes every dependent.
    pub fn clear(&self) {
        let mut storage = self.storage.borrow_mut();
        let telling = storage.telling > 0;
        if let Some(several) = &mut storage.several {
            if telling {
                // `Set.clear()` during iteration ends it: every entry is a tombstone now.
                for entry in several.iter_mut() {
                    *entry = None;
                }
            } else {
                several.clear();
            }
        }
        storage.only = None;
    }

    /// The source changed in the current batch: every dependent is marked (flags only).
    pub fn invalidate(&self) {
        self.tell(&mut |dependent| dependent.invalidate());
    }

    /// The source's document was retired in the current batch: every dependent is told.
    pub fn source_retired(&self, visited: &mut Visited) {
        self.tell(&mut |dependent| dependent.source_retired(visited));
    }

    /// Runs one tell, accounting for a removal or a clear made inside it.
    fn tell(&self, tell: &mut dyn FnMut(&Rc<dyn Dependent>)) {
        self.storage.borrow_mut().telling += 1;
        self.walk(tell);
        let mut storage = self.storage.borrow_mut();
        storage.telling -= 1;
        if storage.telling == 0 {
            compact(&mut storage);
        }
    }

    /// The original's `#tell`: a list's iteration while there is a list, else the single dependent and
    /// whatever replaced it meanwhile.
    fn walk(&self, tell: &mut dyn FnMut(&Rc<dyn Dependent>)) {
        // "One removed and added again is one new entry, told again at the end" - and once more, not
        // forever: a dependent that re-adds itself on every tell would otherwise keep the walk
        // running. The count is per walk, keyed by identity, so a second removal and re-add is the
        // last time that dependent is told.
        let mut told: Vec<(*const (), u8)> = Vec::new();
        loop {
            if self.storage.borrow().several.is_some() {
                self.walk_list(tell);
                return;
            }
            let (only, entry) = {
                let storage = self.storage.borrow();
                match &storage.only {
                    Some(only) => (Rc::clone(only), storage.entry),
                    None => return,
                }
            };
            let at = identity(&only);
            let count = told
                .iter_mut()
                .find(|(seen, _)| *seen == at)
                .map(|(_, count)| count);
            match count {
                Some(count) if *count >= 2 => return,
                Some(count) => *count += 1,
                None => told.push((at, 1)),
            }
            tell(&only);
            let (made, first_is_the_one_told) = {
                let storage = self.storage.borrow();
                let made = storage.several.as_ref().map(|several| {
                    several
                        .iter()
                        .flatten()
                        .cloned()
                        .collect::<Vec<Rc<dyn Dependent>>>()
                });
                let same = storage
                    .only
                    .as_ref()
                    .is_some_and(|current| identity(current) == identity(&only))
                    && storage.entry == entry;
                (made, same)
            };
            if let Some(rest) = made {
                // A list was made meanwhile. Still around the entry just told: that is its first, and
                // the rest follows it.
                for dependent in rest.into_iter().skip(usize::from(first_is_the_one_told)) {
                    tell(&dependent);
                }
                return;
            }
            // The same entry, or none: all were told. Another entry took its place: it is told next.
            if self.storage.borrow().entry == entry {
                return;
            }
        }
    }

    /// A list's iteration: re-read the next entry after every tell, since a tell may change it.
    fn walk_list(&self, tell: &mut dyn FnMut(&Rc<dyn Dependent>)) {
        let mut index = 0;
        loop {
            let entry = {
                let storage = self.storage.borrow();
                storage
                    .several
                    .as_ref()
                    .and_then(|several| several.get(index).cloned())
            };
            match entry {
                Some(Some(dependent)) => {
                    index += 1;
                    tell(&dependent);
                }
                Some(None) => index += 1,
                None => return,
            }
        }
    }
}

/// A dependent's identity: the address of the `Rc` that holds it.
fn identity(dependent: &Rc<dyn Dependent>) -> *const () {
    Rc::as_ptr(dependent) as *const ()
}

/// Drops tombstones and collapses a list of one back to the single slot.
fn compact(storage: &mut Storage) {
    let Some(several) = &mut storage.several else {
        return;
    };
    if several.iter().all(Option::is_some) {
        return;
    }
    several.retain(Option::is_some);
    if let [Some(only)] = several.as_slice() {
        storage.only = Some(Rc::clone(only));
        storage.several = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A tell closure: the log, the list and the very `Rc` being told.
    type Tell = Box<dyn Fn(&Rc<RefCell<Vec<String>>>, &Rc<Dependents>, &Rc<dyn Dependent>)>;

    /// One live recorder: the label its `tell` closure reaches it by, and its handle.
    struct Handles(RefCell<Vec<(&'static str, Rc<dyn Dependent>)>>);

    impl Handles {
        /// The handle of `label`, if a recorder with that label lives.
        fn of(&self, label: &'static str) -> Option<Rc<dyn Dependent>> {
            self.0
                .borrow()
                .iter()
                .find(|(candidate, _)| *candidate == label)
                .map(|(_, handle)| Rc::clone(handle))
        }
    }

    /// A dependent that logs its label when told, then runs `tell`.
    struct Recorder {
        label: &'static str,
        log: Rc<RefCell<Vec<String>>>,
        dependents: Rc<Dependents>,
        tell: Tell,
        handles: Rc<Handles>,
    }

    impl Recorder {
        /// This recorder's own handle, which its `tell` may remove or re-add.
        fn this(&self) -> Rc<dyn Dependent> {
            self.handles
                .of(self.label)
                .expect("the recorder is registered")
        }
    }

    impl Dependent for Recorder {
        fn invalidate(&self) {
            self.log.borrow_mut().push(self.label.to_string());
            (self.tell)(&self.log, &self.dependents, &self.this());
        }

        fn source_retired(&self, visited: &mut Visited) {
            let text = format!("{} ({})", self.label, visited.len());
            self.log.borrow_mut().push(text);
            (self.tell)(&self.log, &self.dependents, &self.this());
        }
    }

    /// A recorder that does nothing when told: the single-slot cases do not need a handle.
    struct Plain {
        label: &'static str,
        log: Rc<RefCell<Vec<String>>>,
    }

    impl Dependent for Plain {
        fn invalidate(&self) {
            self.log.borrow_mut().push(self.label.to_string());
        }

        fn source_retired(&self, visited: &mut Visited) {
            let text = format!("{} ({})", self.label, visited.len());
            self.log.borrow_mut().push(text);
        }
    }

    /// A source's dependents, the log they write to, and where the recorders' handles live.
    struct Fixture {
        dependents: Rc<Dependents>,
        log: Rc<RefCell<Vec<String>>>,
        handles: Rc<Handles>,
    }

    impl Fixture {
        fn new() -> Fixture {
            Fixture {
                dependents: Rc::new(Dependents::new()),
                log: Rc::new(RefCell::new(Vec::new())),
                handles: Rc::new(Handles(RefCell::new(Vec::new()))),
            }
        }

        /// A dependent that only logs.
        fn plain(&self, label: &'static str) -> Rc<dyn Dependent> {
            Rc::new(Plain {
                label,
                log: Rc::clone(&self.log),
            })
        }

        /// A dependent that logs, then runs `tell`.
        fn recorder(&self, label: &'static str, tell: Tell) -> Rc<dyn Dependent> {
            let made: Rc<dyn Dependent> = Rc::new(Recorder {
                label,
                log: Rc::clone(&self.log),
                dependents: Rc::clone(&self.dependents),
                tell,
                handles: Rc::clone(&self.handles),
            });
            self.handles.0.borrow_mut().push((label, Rc::clone(&made)));
            made
        }

        /// What the log holds, in order.
        fn told(&self) -> Vec<String> {
            self.log.borrow().clone()
        }
    }

    #[test]
    fn counts_none_one_and_several_and_adding_one_twice_adds_it_once() {
        let fixture = Fixture::new();
        let dependents = &fixture.dependents;
        let (a, b) = (fixture.plain("a"), fixture.plain("b"));
        assert_eq!(dependents.size(), 0);
        dependents.add(&a);
        dependents.add(&a);
        assert_eq!(dependents.size(), 1);
        dependents.add(&b);
        dependents.add(&b);
        dependents.add(&a);
        assert_eq!(dependents.size(), 2);
    }

    #[test]
    fn removes_one_the_only_one_and_one_that_is_none() {
        let fixture = Fixture::new();
        let dependents = &fixture.dependents;
        let (a, b, c) = (fixture.plain("a"), fixture.plain("b"), fixture.plain("c"));
        dependents.delete(&a);
        dependents.add(&a);
        dependents.delete(&b);
        assert_eq!(dependents.size(), 1);
        dependents.delete(&a);
        assert_eq!(dependents.size(), 0);
        dependents.add(&a);
        dependents.add(&b);
        dependents.add(&c);
        dependents.delete(&b);
        dependents.delete(&b);
        assert_eq!(dependents.size(), 2);
        dependents.clear();
        assert_eq!(dependents.size(), 0);
    }

    #[test]
    fn marks_every_dependent_once_in_the_order_added() {
        let fixture = Fixture::new();
        let dependents = &fixture.dependents;
        dependents.invalidate();
        dependents.add(&fixture.plain("a"));
        dependents.invalidate();
        dependents.add(&fixture.plain("b"));
        dependents.add(&fixture.plain("c"));
        dependents.invalidate();
        assert_eq!(fixture.told(), vec!["a", "a", "b", "c"]);
    }

    #[test]
    fn marks_a_dependent_added_during_the_mark_of_the_only_one_and_none_removed_during_it() {
        let fixture = Fixture::new();
        let late = fixture.plain("late");
        let first = fixture.recorder(
            "first",
            Box::new(move |_, dependents, _| dependents.add(&late)),
        );
        fixture.dependents.add(&first);
        fixture.dependents.invalidate();
        assert_eq!(fixture.told(), vec!["first", "late"]);

        let fixture = Fixture::new();
        let leaving = fixture.recorder(
            "leaving",
            Box::new(|_, dependents, self_| dependents.delete(self_)),
        );
        fixture.dependents.add(&leaving);
        fixture.dependents.invalidate();
        fixture.dependents.invalidate();
        assert_eq!(fixture.told(), vec!["leaving"]);
        assert_eq!(fixture.dependents.size(), 0);
    }

    #[test]
    fn marks_the_one_that_replaced_the_only_one_during_its_mark() {
        let fixture = Fixture::new();
        let next = fixture.plain("next");
        let first = fixture.recorder(
            "first",
            Box::new(move |_, dependents, self_| {
                dependents.delete(self_);
                dependents.add(&next);
            }),
        );
        fixture.dependents.add(&first);
        fixture.dependents.invalidate();
        assert_eq!(fixture.told(), vec!["first", "next"]);
        assert_eq!(fixture.dependents.size(), 1);
    }

    #[test]
    fn tells_of_a_retirement_the_one_the_only_one_added_while_it_was_told() {
        let fixture = Fixture::new();
        let late = fixture.plain("late");
        let first = fixture.recorder(
            "first",
            Box::new(move |_, dependents, _| dependents.add(&late)),
        );
        fixture.dependents.add(&first);
        fixture.dependents.source_retired(&mut Visited::new());
        assert_eq!(fixture.told(), vec!["first (0)", "late (0)"]);
    }

    #[test]
    fn marks_the_only_one_again_when_it_removed_and_added_itself_during_its_mark() {
        let fixture = Fixture::new();
        let again = fixture.recorder(
            "again",
            Box::new(|_, dependents, self_| {
                dependents.delete(self_);
                dependents.add(self_);
            }),
        );
        fixture.dependents.add(&again);
        fixture.dependents.invalidate();
        assert_eq!(fixture.told(), vec!["again", "again"]);
        assert_eq!(fixture.dependents.size(), 1);
    }

    #[test]
    fn marks_the_only_one_again_then_the_one_it_added_when_it_removed_and_added_itself_before() {
        let fixture = Fixture::new();
        let late = fixture.plain("late");
        let again = fixture.recorder(
            "again",
            Box::new(move |_, dependents, self_| {
                dependents.delete(self_);
                dependents.add(self_);
                dependents.add(&late);
            }),
        );
        fixture.dependents.add(&again);
        fixture.dependents.invalidate();
        assert_eq!(fixture.told(), vec!["again", "again", "late"]);
        assert_eq!(fixture.dependents.size(), 2);
    }

    #[test]
    fn marks_the_one_added_after_a_clear_during_a_mark_and_none_of_the_cleared() {
        let fixture = Fixture::new();
        let next = fixture.plain("next");
        let clearing = fixture.recorder(
            "clearing",
            Box::new(move |_, dependents, _| {
                dependents.clear();
                dependents.add(&next);
            }),
        );
        fixture.dependents.add(&clearing);
        fixture.dependents.add(&fixture.plain("cleared"));
        fixture.dependents.invalidate();
        assert_eq!(fixture.told(), vec!["clearing", "next"]);
        assert_eq!(fixture.dependents.size(), 1);
    }

    #[test]
    fn a_dependent_removed_during_the_tell_of_a_list_is_not_told_and_the_rest_still_is() {
        let fixture = Fixture::new();
        let doomed = fixture.plain("doomed");
        let removed = Rc::clone(&doomed);
        let remover = fixture.recorder(
            "remover",
            Box::new(move |_, dependents, _| dependents.delete(&removed)),
        );
        fixture.dependents.add(&remover);
        fixture.dependents.add(&doomed);
        fixture.dependents.add(&fixture.plain("last"));
        fixture.dependents.invalidate();
        // The iteration reaches `doomed` after it was removed, so it is not told; `last` is.
        assert_eq!(fixture.told(), vec!["remover", "last"]);
        assert_eq!(fixture.dependents.size(), 2);
    }

    #[test]
    fn tells_every_dependent_of_a_retirement_with_what_was_visited() {
        let fixture = Fixture::new();
        let dependents = &fixture.dependents;
        let mut visited = Visited::new();
        dependents.source_retired(&mut visited);
        dependents.add(&fixture.plain("a"));
        dependents.source_retired(&mut visited);
        dependents.add(&fixture.plain("b"));
        dependents.source_retired(&mut visited);
        assert_eq!(fixture.told(), vec!["a (0)", "a (0)", "b (0)"]);
    }

    #[test]
    fn a_visited_dependent_is_recognized_by_its_identity() {
        let fixture = Fixture::new();
        let mut visited = Visited::new();
        let (a, b) = (fixture.plain("a"), fixture.plain("b"));
        assert!(visited.insert(&a));
        assert!(!visited.insert(&a));
        assert!(!visited.has(&b));
        assert!(visited.insert(&b));
        assert_eq!(visited.len(), 2);
    }

    #[test]
    fn a_list_of_one_collapses_back_to_the_single_slot() {
        let fixture = Fixture::new();
        let dependents = &fixture.dependents;
        let (a, b) = (fixture.plain("a"), fixture.plain("b"));
        dependents.add(&a);
        dependents.add(&b);
        dependents.delete(&b);
        // The list is gone and `a` is the single dependent again.
        assert!(dependents.storage.borrow().several.is_none());
        assert_eq!(dependents.size(), 1);
        dependents.invalidate();
        assert_eq!(fixture.told(), vec!["a"]);
    }
}
