// Identity caches that hold their owner weakly: the Rust shape of the `WeakMap`s the original caches by.
//
// The original caches per owner object with a `WeakMap`: a contract version's granted members, a
// principal's key. Nothing evicts an entry, because the entry goes with the owner.
//
// Rust has no weak reference into a value it does not own, so a `WeakMap` maps onto two shapes here,
// and which one is right depends on who owns the entry's owner:
//
// * a field on the owner, when the cache has one owner: a contract's versions live in its data, a
//   snapshot's compiled validator lives in the snapshot. Nothing can outlive the owner, so nothing
//   needs a weak handle.
// * [`OwnerCache`], when other code holds the owner too: the cache keeps a `Weak` handle and an entry
//   stops upgrading once its owner is collected. That is a `WeakMap` exactly, and
//   [`OwnerCache::entry_count`] is what the eviction tests assert against.
//
// A cache that keeps its key alive is what the design forbids ("no module-level strong caches"); this
// module is the allowed version of it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

/// One cache entry: the weak owner handle and what is cached for it.
type Entry<K, V> = (Weak<K>, Rc<V>);

/// A module-level cache keyed by a weak owner handle.
///
/// An entry lives exactly as long as its owner. Two equal values are two owners: the key is the
/// owner's address, because the original's keys are object identities.
pub struct OwnerCache<K, V> {
    entries: RefCell<HashMap<OwnerId, Entry<K, V>>>,
}

impl<K, V> OwnerCache<K, V> {
    /// An empty cache.
    pub fn new() -> OwnerCache<K, V> {
        OwnerCache {
            entries: RefCell::new(HashMap::new()),
        }
    }

    /// The value of `owner`: made by `make` on the first call, kept while `owner` lives.
    ///
    /// `make` must not write an entry for the same owner: the entry is inserted after it returned.
    pub fn get_or_insert_with(&self, owner: &Rc<K>, make: impl FnOnce() -> V) -> Rc<V> {
        let id = OwnerId(Rc::as_ptr(owner) as *const ());
        if let Some(value) = self.get(owner) {
            return value;
        }
        let made = Rc::new(make());
        self.entries
            .borrow_mut()
            .insert(id, (Rc::downgrade(owner), Rc::clone(&made)));
        made
    }

    /// The value of `owner`, if one is kept and its owner is still alive.
    pub fn get(&self, owner: &Rc<K>) -> Option<Rc<V>> {
        let id = OwnerId(Rc::as_ptr(owner) as *const ());
        let entries = self.entries.borrow();
        let (weak, value) = entries.get(&id)?;
        // A dead entry means a different owner used this address since; its value is not this one's.
        (weak.strong_count() > 0).then(|| Rc::clone(value))
    }

    /// Drops every entry whose owner was collected, and returns how many entries remain.
    ///
    /// The library does not call this: a dead entry is replaced when a new owner lands on the same
    /// address. The eviction tests do, because they must observe that the map does not grow.
    pub fn prune(&self) -> usize {
        let mut entries = self.entries.borrow_mut();
        entries.retain(|_, (weak, _)| weak.strong_count() > 0);
        entries.len()
    }

    /// How many entries the map holds, collected owners included.
    pub fn entry_count(&self) -> usize {
        self.entries.borrow().len()
    }
}

impl<K, V> Default for OwnerCache<K, V> {
    fn default() -> OwnerCache<K, V> {
        OwnerCache::new()
    }
}

/// An owner's address, which is its identity.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
struct OwnerId(*const ());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_made_once_and_shared_while_its_owner_lives() {
        let cache: OwnerCache<u32, String> = OwnerCache::new();
        let owner = Rc::new(7);
        let mut calls = 0;
        let first = cache.get_or_insert_with(&owner, || {
            calls += 1;
            "seven".to_string()
        });
        let second = cache.get_or_insert_with(&owner, || {
            calls += 1;
            "other".to_string()
        });
        // One make, one value: the second call finds the entry.
        assert_eq!(calls, 1);
        assert!(Rc::ptr_eq(&first, &second));
        assert_eq!(&*first, "seven");
    }

    #[test]
    fn two_owners_of_equal_value_are_two_entries() {
        let cache: OwnerCache<u32, String> = OwnerCache::new();
        let a = Rc::new(1);
        let b = Rc::new(1);
        let from_a = cache.get_or_insert_with(&a, || "a".to_string());
        let from_b = cache.get_or_insert_with(&b, || "b".to_string());
        // The key is the owner's address, as the original's `WeakMap` keys by object identity.
        assert_eq!(&*from_a, "a");
        assert_eq!(&*from_b, "b");
        assert_eq!(cache.entry_count(), 2);
    }

    #[test]
    fn an_entry_goes_when_its_owner_is_collected() {
        let cache: OwnerCache<u32, String> = OwnerCache::new();
        {
            let owner = Rc::new(3);
            cache.get_or_insert_with(&owner, || "three".to_string());
            assert_eq!(cache.entry_count(), 1);
        }
        // The owner is gone, so nothing upgrades its handle: the entry is dead, and a prune drops it.
        assert_eq!(cache.prune(), 0);
        assert_eq!(cache.entry_count(), 0);
    }

    #[test]
    fn a_dead_entry_is_not_handed_to_a_new_owner_at_the_same_address() {
        let cache: OwnerCache<u32, String> = OwnerCache::new();
        let address = {
            let owner = Rc::new(5);
            cache.get_or_insert_with(&owner, || "five".to_string());
            Rc::as_ptr(&owner)
        };
        // A new owner may reuse the address; if it does, the stale value must not be its value.
        let fresh = Rc::new(5);
        if Rc::as_ptr(&fresh) == address {
            assert!(cache.get(&fresh).is_none());
        }
        let made = cache.get_or_insert_with(&fresh, || "fresh".to_string());
        assert_eq!(&*made, "fresh");
    }
}
