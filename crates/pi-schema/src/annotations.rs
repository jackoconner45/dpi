// Annotation tracking for `unevaluatedProperties` and `unevaluatedItems`.
//
// `unevaluatedProperties: false` has to know which properties some other keyword already evaluated, and
// `unevaluatedItems` which items. A schema that uses either one compiles into an *annotating* check: a
// closure that also records what it evaluated into an [`Annotations`] value. Only those schemas pay for
// it; every other schema compiles into a plain check.
//
// The rules the original implements, and this follows:
//
//   * a passing `anyOf`/`oneOf` branch contributes its annotations, and a failing one contributes none;
//   * a failing `if` contributes none, and a passing `if` contributes even without a `then`;
//   * `unevaluatedProperties` and `unevaluatedItems` see only the annotations of their own schema, never
//     those a sibling keyword of the parent produced, which is what `isolate_annotations` is for.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use crate::checks::Check;
use crate::regex::Regex;
use crate::value::Value;

/// What a schema evaluated: property names (or all of them), the evaluated item prefix, and the items
/// matched by `contains`.
#[derive(Clone, Debug, Default)]
pub struct Annotations {
    /// The property names a schema evaluated; `None` until one is added.
    pub props: Option<BTreeSet<String>>,
    /// Whether every property was evaluated (an open schema, or `unevaluatedProperties` itself).
    pub all_props: bool,
    /// The length of the evaluated item prefix.
    pub items: usize,
    /// Whether every item was evaluated.
    pub all_items: bool,
    /// The indexes `contains` matched.
    pub indexes: Option<BTreeSet<usize>>,
}

impl Annotations {
    /// Empty annotations.
    pub fn new() -> Annotations {
        Annotations::default()
    }

    fn add_prop(&mut self, key: &str) {
        self.props
            .get_or_insert_with(BTreeSet::new)
            .insert(key.to_string());
    }

    fn add_index(&mut self, index: usize) {
        self.indexes.get_or_insert_with(BTreeSet::new).insert(index);
    }

    fn merge(&mut self, other: &Annotations) {
        if let Some(props) = &other.props {
            for key in props {
                self.add_prop(key);
            }
        }
        self.all_props |= other.all_props;
        self.items = self.items.max(other.items);
        self.all_items |= other.all_items;
        if let Some(indexes) = &other.indexes {
            for index in indexes {
                self.add_index(*index);
            }
        }
    }
}

/// A check that records what it evaluated into `annotations` when it passes.
pub type AnnotatingCheck = Rc<dyn Fn(&Value, &mut Annotations) -> bool>;

/// The indirection a recursive reference goes through, in annotating position.
pub struct AnnotatingSlot {
    check: RefCell<Option<AnnotatingCheck>>,
}

impl AnnotatingSlot {
    /// An empty slot.
    pub fn new() -> Rc<AnnotatingSlot> {
        Rc::new(AnnotatingSlot {
            check: RefCell::new(None),
        })
    }

    /// Fills the slot.
    pub fn set(&self, check: AnnotatingCheck) {
        *self.check.borrow_mut() = Some(check);
    }

    /// The check that reads the slot.
    pub fn check(slot: &Rc<AnnotatingSlot>) -> AnnotatingCheck {
        let slot = Rc::clone(slot);
        Rc::new(
            move |value, annotations| match slot.check.borrow().as_ref() {
                Some(check) => check(value, annotations),
                None => false,
            },
        )
    }
}

/// `true`: every value passes and nothing is evaluated.
pub fn annotating_true() -> AnnotatingCheck {
    Rc::new(|_, _| true)
}

/// `false`: no value passes.
pub fn annotating_false() -> AnnotatingCheck {
    Rc::new(|_, _| false)
}

/// A plain check in annotating position: it evaluates nothing that `unevaluated*` sees.
pub fn ignore_annotations(check: Check) -> AnnotatingCheck {
    Rc::new(move |value, _| check(value))
}

/// An annotating check run as a plain check, with fresh annotations.
pub fn with_fresh_annotations(check: AnnotatingCheck) -> Check {
    Rc::new(move |value| {
        let mut annotations = Annotations::new();
        check(value, &mut annotations)
    })
}

/// `check` with `uri` pushed onto the dynamic scope while it runs.
pub fn scoped_annotating(
    scope: Rc<RefCell<Vec<String>>>,
    uri: String,
    check: AnnotatingCheck,
) -> AnnotatingCheck {
    Rc::new(move |value, annotations| {
        scope.borrow_mut().push(uri.clone());
        let ok = check(value, annotations);
        scope.borrow_mut().pop();
        ok
    })
}

/// `unevaluated*` sees only the annotations of its own schema, never those of its siblings in the parent.
pub fn isolate_annotations(check: AnnotatingCheck) -> AnnotatingCheck {
    Rc::new(move |value, annotations| {
        let mut own = Annotations::new();
        if !check(value, &mut own) {
            return false;
        }
        annotations.merge(&own);
        true
    })
}

/// The non-annotating keywords, then each annotating part in order.
pub fn annotate_all(plain: Check, parts: Vec<AnnotatingCheck>) -> AnnotatingCheck {
    Rc::new(move |value, annotations| {
        if !plain(value) {
            return false;
        }
        parts.iter().all(|part| part(value, annotations))
    })
}

/// `properties`, `patternProperties` and `additionalProperties`.
pub fn annotate_object(
    props: Vec<(Rc<str>, Check)>,
    patterns: Vec<(Rc<Regex>, Check)>,
    additional: Option<Check>,
) -> AnnotatingCheck {
    let declared: std::collections::HashSet<Rc<str>> =
        props.iter().map(|(key, _)| Rc::clone(key)).collect();
    Rc::new(move |value, annotations| {
        if !value.is_object() {
            return true;
        }
        let mut seen: Vec<String> = Vec::new();
        for (key, check) in &props {
            let Some(item) = value.get(key) else {
                continue;
            };
            if !check(item) {
                return false;
            }
            seen.push(key.to_string());
        }
        for (key, item) in value.properties() {
            let mut matched = declared.contains(key);
            for (pattern, check) in &patterns {
                if pattern.test(key) {
                    if !check(item) {
                        return false;
                    }
                    matched = true;
                    seen.push(key.to_string());
                }
            }
            if !matched {
                if let Some(additional) = &additional {
                    if !additional(item) {
                        return false;
                    }
                    seen.push(key.to_string());
                }
            }
        }
        for key in seen {
            annotations.add_prop(&key);
        }
        true
    })
}

/// `prefixItems`/`items`/`additionalItems` and `contains` with its bounds.
pub fn annotate_array(
    prefix: Vec<Check>,
    rest: Option<Check>,
    contains: Option<Check>,
    min_contains: usize,
    max_contains: Option<usize>,
) -> AnnotatingCheck {
    Rc::new(move |value, annotations| {
        let Value::Array(items) = value else {
            return true;
        };
        let matched = items.len().min(prefix.len());
        for index in 0..matched {
            if !prefix[index](&items[index]) {
                return false;
            }
        }
        if let Some(rest) = &rest {
            for item in &items[prefix.len().min(items.len())..] {
                if !rest(item) {
                    return false;
                }
            }
            annotations.all_items = true;
        }
        annotations.items = annotations.items.max(matched);
        if let Some(contains) = &contains {
            let mut count = 0;
            for (index, item) in items.iter().enumerate() {
                if contains(item) {
                    count += 1;
                    annotations.add_index(index);
                }
            }
            if count < min_contains || max_contains.is_some_and(|max| count > max) {
                return false;
            }
        }
        true
    })
}

/// `anyOf` (or `oneOf` when `exactly_one`): every passing branch contributes its annotations.
pub fn annotate_any(branches: Vec<AnnotatingCheck>, exactly_one: bool) -> AnnotatingCheck {
    Rc::new(move |value, annotations| {
        let mut count = 0;
        for branch in &branches {
            let mut own = Annotations::new();
            if branch(value, &mut own) {
                count += 1;
                annotations.merge(&own);
            }
        }
        if exactly_one { count == 1 } else { count > 0 }
    })
}

/// `if`, `then` and `else`: a passing `if` contributes its annotations even without `then`.
pub fn annotate_if(
    condition: AnnotatingCheck,
    then: Option<AnnotatingCheck>,
    otherwise: Option<AnnotatingCheck>,
) -> AnnotatingCheck {
    Rc::new(move |value, annotations| {
        let mut own = Annotations::new();
        if condition(value, &mut own) {
            annotations.merge(&own);
            return then.as_ref().is_none_or(|then| then(value, annotations));
        }
        otherwise
            .as_ref()
            .is_none_or(|otherwise| otherwise(value, annotations))
    })
}

/// One `dependentSchemas` entry.
pub fn annotate_dependent(key: Rc<str>, check: AnnotatingCheck) -> AnnotatingCheck {
    Rc::new(move |value, annotations| {
        !value.is_object() || value.get(&key).is_none() || check(value, annotations)
    })
}

/// `unevaluatedProperties`: every property no other keyword evaluated passes `check`.
pub fn unevaluated_properties(check: Check) -> AnnotatingCheck {
    Rc::new(move |value, annotations| {
        if !value.is_object() || annotations.all_props {
            return true;
        }
        for (key, item) in value.properties() {
            let evaluated = annotations
                .props
                .as_ref()
                .is_some_and(|props| props.contains(&**key));
            if !evaluated && !check(item) {
                return false;
            }
        }
        annotations.all_props = true;
        true
    })
}

/// `unevaluatedItems`: every item no other keyword evaluated passes `check`.
pub fn unevaluated_items(check: Check) -> AnnotatingCheck {
    Rc::new(move |value, annotations| {
        let Value::Array(items) = value else {
            return true;
        };
        if annotations.all_items {
            return true;
        }
        for (index, item) in items.iter().enumerate().skip(annotations.items) {
            let matched = annotations
                .indexes
                .as_ref()
                .is_some_and(|indexes| indexes.contains(&index));
            if !matched && !check(item) {
                return false;
            }
        }
        annotations.all_items = true;
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merging_takes_the_widest_evaluation() {
        let mut a = Annotations::new();
        a.add_prop("x");
        a.items = 2;
        let mut b = Annotations::new();
        b.add_prop("y");
        b.items = 1;
        b.all_items = true;
        a.merge(&b);
        assert_eq!(a.props.as_ref().map(|props| props.len()), Some(2));
        assert_eq!(a.items, 2);
        assert!(a.all_items);
    }
}
