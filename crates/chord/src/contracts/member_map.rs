// A contract version's members, kept in declaration order.
//
// The original keeps each member kind in a `Map`, whose iteration order is insertion order: the
// fingerprint, `memberNames` and the wire's name indexes all depend on it, and `memberOrder` is the one
// place that sorts. A `BTreeMap` would reorder names and change every fingerprint, so this is a list
// with a linear lookup: a contract has a handful of members, and a lookup is one string compare per
// member of one kind.
//
// Lookup is by name and returns the entry; iteration is in declaration order, which is what the
// fingerprint and `memberNames` read.

use crate::data::js::compare_strings;

/// A member kind's members, in declaration order.
pub struct MemberMap<T> {
    entries: Vec<(String, T)>,
}

impl<T> MemberMap<T> {
    /// No members.
    pub const fn new() -> MemberMap<T> {
        MemberMap {
            entries: Vec::new(),
        }
    }

    /// Adds or replaces `member`. A replaced member keeps its position, as `Map.set` does.
    pub fn set(&mut self, member: impl Into<String>, value: T) {
        let member = member.into();
        match self.position(&member) {
            Some(index) => self.entries[index].1 = value,
            None => self.entries.push((member, value)),
        }
    }

    /// Removes `member`, returning its value.
    pub fn remove(&mut self, member: &str) -> Option<T> {
        let index = self.position(member)?;
        Some(self.entries.remove(index).1)
    }

    /// The value of `member`.
    pub fn get(&self, member: &str) -> Option<&T> {
        self.position(member).map(|index| &self.entries[index].1)
    }

    /// Keeps only the members `keep` accepts, in declaration order.
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.entries.retain(|(member, _)| keep(member));
    }

    /// Whether `member` is declared.
    pub fn has(&self, member: &str) -> bool {
        self.position(member).is_some()
    }

    /// The number of members.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no member is declared.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The members in declaration order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &T)> {
        self.entries
            .iter()
            .map(|(member, value)| (member.as_str(), value))
    }

    /// The member names in declaration order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(member, _)| member.as_str())
    }

    /// The member names sorted as JavaScript's `<` sorts them: the order links index them in.
    pub fn sorted_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .entries
            .iter()
            .map(|(member, _)| member.clone())
            .collect();
        names.sort_by(|left, right| compare_strings(left, right));
        names
    }

    fn position(&self, member: &str) -> Option<usize> {
        self.entries.iter().position(|(name, _)| name == member)
    }
}

impl<T> Clone for MemberMap<T>
where
    T: Clone,
{
    fn clone(&self) -> MemberMap<T> {
        MemberMap {
            entries: self.entries.clone(),
        }
    }
}

impl<T> Default for MemberMap<T> {
    fn default() -> MemberMap<T> {
        MemberMap::new()
    }
}

impl<T> std::fmt::Debug for MemberMap<T>
where
    T: std::fmt::Debug,
{
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_map()
            .entries(self.entries.iter().map(|(member, value)| (member, value)))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iteration_is_declaration_order_and_a_replace_keeps_the_position() {
        let mut map = MemberMap::new();
        map.set("b", 1);
        map.set("a", 2);
        map.set("b", 3);
        assert_eq!(map.names().collect::<Vec<_>>(), vec!["b", "a"]);
        assert_eq!(map.get("b"), Some(&3));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn the_sorted_names_are_the_wire_order() {
        let mut map = MemberMap::new();
        map.set("b", ());
        map.set("Z", ());
        map.set("a", ());
        assert_eq!(map.sorted_names(), vec!["Z", "a", "b"]);
    }

    #[test]
    fn a_removed_member_is_gone_and_a_removal_keeps_the_rest_in_order() {
        let mut map = MemberMap::new();
        map.set("a", 1);
        map.set("b", 2);
        map.set("c", 3);
        assert_eq!(map.remove("b"), Some(2));
        assert_eq!(map.remove("b"), None);
        assert_eq!(map.names().collect::<Vec<_>>(), vec!["a", "c"]);
    }
}
