// The operation vocabulary: one tagged value per change of a JSON document, and how a batch of them applies.
//
// The original is `src/delta/index.ts`, the Delta library Chord and Durable share. An operation names its
// verb, and the verb decides its shape:
//
// | Verb | What it changes |
// | --- | --- |
// | `r` | replaces the whole value |
// | `s` | sets the value at a non-empty path |
// | `d` | deletes the member at a non-empty path (an array index splices) |
// | `a` | appends a string at a non-empty path |
// | `t` | trims `n` characters off the front of a string at a non-empty path |
// | `p` | splices an array at a path: index, delete count, items |
// | `m` | reorders an array in place: `new[i] = old[permutation[i]]` |
//
// Only `r` replaces the root, and only `p` and `m` may target it, because a tracked value can itself be an
// array; `s`, `d`, `a` and `t` cannot. [`Op`] is a tagged union over the verb, so a malformed pairing cannot
// be built, and the original's `assertValidOp` has nothing left to check but a path.
//
// A path segment is a string (an object key) or a non-negative integer (an array index). Three segments are
// refused on every path because assigning through them reaches the prototype chain in JavaScript:
// `__proto__`, `constructor` and `prototype`. Ops arrive from a plugin, a tool or a peer, so none of it is
// trusted input (design §22, "Parts are opaque").

use std::collections::BTreeSet;

use dpi_schema::Value as JsonValue;

/// A path segment: an object key, or an array index.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Seg {
    /// An object key.
    Key(String),
    /// An array index.
    Index(u64),
}

impl Seg {
    /// The segment as `String(segment)` writes it: the key, or the index's digits.
    pub fn as_text(&self) -> String {
        match self {
            Seg::Key(key) => key.clone(),
            Seg::Index(index) => index.to_string(),
        }
    }

    /// The segment as JSON: a string, or a number.
    pub fn to_json(&self) -> JsonValue {
        match self {
            Seg::Key(key) => JsonValue::string(key.as_str()),
            Seg::Index(index) => JsonValue::number(*index as f64),
        }
    }
}

/// A path: the segments from the root to a value.
pub type Path = Vec<Seg>;

/// One operation of the decoded vocabulary: paths inline, no `#` and no short forms.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// Replace the whole value.
    Replace(JsonValue),
    /// Set the value at a non-empty path.
    Set(Path, JsonValue),
    /// Delete the member at a non-empty path.
    Delete(Path),
    /// Append a string at a non-empty path.
    Append(Path, String),
    /// Trim `count` characters off the front of a string at a non-empty path.
    Trim(Path, u64),
    /// Splice an array at a path: at `index`, removing `delete` elements, inserting `items`.
    Patch {
        /// The array's path; empty for the root.
        path: Path,
        /// Where the splice starts.
        index: u64,
        /// How many elements it removes.
        delete: u64,
        /// The elements it inserts.
        items: Vec<JsonValue>,
    },
    /// Reorder an array at a path: `new[i] = old[permutation[i]]`.
    Move {
        /// The array's path; empty for the root.
        path: Path,
        /// The permutation.
        permutation: Vec<u64>,
    },
}

impl Op {
    /// The verb, as the wire spells it.
    pub fn verb(&self) -> &'static str {
        match self {
            Op::Replace(_) => "r",
            Op::Set(..) => "s",
            Op::Delete(_) => "d",
            Op::Append(..) => "a",
            Op::Trim(..) => "t",
            Op::Patch { .. } => "p",
            Op::Move { .. } => "m",
        }
    }

    /// The path the op changes; a replacement changes the root.
    pub fn path(&self) -> &[Seg] {
        match self {
            Op::Replace(_) => &[],
            Op::Set(path, _) | Op::Delete(path) | Op::Append(path, _) | Op::Trim(path, _) => path,
            Op::Patch { path, .. } | Op::Move { path, .. } => path,
        }
    }

    /// The op as the original's tuple: `["s", path, value]`, `["p", path, index, delete, items]`.
    pub fn to_json(&self) -> JsonValue {
        let path =
            |path: &Path| JsonValue::array(path.iter().map(Seg::to_json).collect::<Vec<_>>());
        match self {
            Op::Replace(value) => JsonValue::array([JsonValue::string("r"), value.clone()]),
            Op::Set(p, value) => JsonValue::array([JsonValue::string("s"), path(p), value.clone()]),
            Op::Delete(p) => JsonValue::array([JsonValue::string("d"), path(p)]),
            Op::Append(p, text) => JsonValue::array([
                JsonValue::string("a"),
                path(p),
                JsonValue::string(text.as_str()),
            ]),
            Op::Trim(p, count) => JsonValue::array([
                JsonValue::string("t"),
                path(p),
                JsonValue::number(*count as f64),
            ]),
            Op::Patch {
                path: p,
                index,
                delete,
                items,
            } => JsonValue::array([
                JsonValue::string("p"),
                path(p),
                JsonValue::number(*index as f64),
                JsonValue::number(*delete as f64),
                JsonValue::array(items.clone()),
            ]),
            Op::Move {
                path: p,
                permutation,
            } => JsonValue::array([
                JsonValue::string("m"),
                path(p),
                JsonValue::array(
                    permutation
                        .iter()
                        .map(|index| JsonValue::number(*index as f64))
                        .collect::<Vec<_>>(),
                ),
            ]),
        }
    }
}

/// The segments that reach the prototype chain, refused on every path.
///
/// `JSON.parse` is safe by itself (`__proto__` becomes an own property); what is not safe is
/// `parent[key] = value`, which is what an applier does, and a path is data.
pub const RESERVED_SEGMENTS: [&str; 3] = ["__proto__", "constructor", "prototype"];

/// Why an op cannot be applied: an unsafe path, an unresolvable one, or a malformed op.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpError {
    /// A path segment that reaches the prototype chain, or an array index out of range.
    Unsafe(Seg),
    /// A path that does not resolve to what the op needs.
    Path(Path),
    /// The op's shape is wrong for its verb: a root path where one is required, a permutation that is no
    /// bijection.
    Shape(String),
}

impl std::fmt::Display for OpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpError::Unsafe(segment) => {
                write!(formatter, "unsafe path segment: {}", segment.as_text())
            }
            OpError::Path(path) => {
                let text = JsonValue::array(path.iter().map(Seg::to_json).collect::<Vec<_>>());
                write!(
                    formatter,
                    "unresolvable path: {}",
                    dpi_schema::json::stringify(&text)
                )
            }
            OpError::Shape(problem) => formatter.write_str(problem),
        }
    }
}

impl std::error::Error for OpError {}

/// Refuses an unsafe path before it is applied.
pub fn assert_safe_path(path: &[Seg]) -> Result<(), OpError> {
    for segment in path {
        if let Seg::Key(key) = segment {
            if RESERVED_SEGMENTS.contains(&key.as_str()) {
                return Err(OpError::Unsafe(segment.clone()));
            }
        }
    }
    Ok(())
}

/// Whether `ops` begins with a replacement: a batch that does begins from a whole value.
pub fn is_base(ops: &[Op]) -> bool {
    matches!(ops.first(), Some(Op::Replace(_)))
}

/// Whether `op` replaces the whole value.
pub fn is_replace(op: &Op) -> bool {
    matches!(op, Op::Replace(_))
}

/// Applies `ops` to `target`, returning the new root.
///
/// A replacement hands its value over as it is; every other op rebuilds the containers on its path, so a
/// value a replica already published is never mutated under it. The original's `apply` mutates in place and
/// its `applyImmutable` copies along the path; a Rust `Value` is shared by `Rc`, so one applier does both
/// and [`apply_immutable`] is its name for the guarantee.
pub fn apply(target: &JsonValue, ops: &[Op]) -> Result<JsonValue, OpError> {
    let mut root = target.clone();
    for op in ops {
        root = apply_op(root, op)?;
    }
    Ok(root)
}

/// Applies `ops` without mutating `target`: the guarantee a published revision needs.
pub fn apply_immutable(target: &JsonValue, ops: &[Op]) -> Result<JsonValue, OpError> {
    apply(target, ops)
}

fn apply_op(root: JsonValue, op: &Op) -> Result<JsonValue, OpError> {
    match op {
        Op::Replace(value) => Ok(value.clone()),
        Op::Patch {
            path,
            index,
            delete,
            items,
        } => {
            assert_safe_path(path)?;
            let mut array = resolve_array(&root, path)?;
            let index = *index as usize;
            if index > array.len() {
                return Err(OpError::Path(path.clone()));
            }
            let delete = (*delete as usize).min(array.len().saturating_sub(index));
            array.splice(index..index + delete, items.iter().cloned());
            set_at(&root, path, JsonValue::array(array))
        }
        Op::Move { path, permutation } => {
            assert_safe_path(path)?;
            let array = resolve_array(&root, path)?;
            if array.len() != permutation.len() || !is_permutation(permutation) {
                return Err(OpError::Path(path.clone()));
            }
            let moved: Vec<JsonValue> = permutation
                .iter()
                .map(|source| array[*source as usize].clone())
                .collect();
            set_at(&root, path, JsonValue::array(moved))
        }
        Op::Set(path, _) => {
            // The value is handed on by `apply_to_parent`, which reads it from the op.
            assert_safe_path(path)?;
            let (container, last) = split_last(path)?;
            let parent = resolve(&root, container)?;
            let updated = apply_to_parent(&parent, last, op)?;
            set_at(&root, container, updated)
        }
        Op::Delete(_) | Op::Append(..) | Op::Trim(..) => {
            let path = op.path();
            assert_safe_path(path)?;
            let (container, last) = split_last(path)?;
            let parent = resolve(&root, container)?;
            let updated = apply_to_parent(&parent, last, op)?;
            set_at(&root, container, updated)
        }
    }
}

/// Applies `s`, `d`, `a` or `t` to its parent container, returning the new container.
fn apply_to_parent(parent: &JsonValue, last: &Seg, op: &Op) -> Result<JsonValue, OpError> {
    match parent {
        JsonValue::Array(items) => {
            let Seg::Index(index) = last else {
                return Err(OpError::Unsafe(last.clone()));
            };
            let index = *index as usize;
            let mut items = items.as_ref().clone();
            // An index may address an existing element or append exactly one past the end: a sparse array
            // does not survive a JSON round trip, and `arr[4294967290] = x` would allocate a huge one.
            if index > items.len() {
                return Err(OpError::Unsafe(last.clone()));
            }
            match op {
                Op::Set(_, value) => {
                    if index == items.len() {
                        items.push(value.clone());
                    } else {
                        items[index] = value.clone();
                    }
                }
                Op::Delete(_) => {
                    if index >= items.len() {
                        return Err(OpError::Path(vec![last.clone()]));
                    }
                    items.remove(index);
                }
                Op::Append(_, text) => {
                    let Some(JsonValue::String(current)) = items.get(index) else {
                        return Err(OpError::Path(vec![last.clone()]));
                    };
                    items[index] = JsonValue::string(format!("{current}{text}"));
                }
                Op::Trim(_, count) => {
                    let Some(JsonValue::String(current)) = items.get(index) else {
                        return Err(OpError::Path(vec![last.clone()]));
                    };
                    items[index] = JsonValue::string(trim(current, *count));
                }
                _ => return Err(OpError::Shape(format!("{} is no member op", op.verb()))),
            }
            Ok(JsonValue::array(items))
        }
        JsonValue::Object(object) => {
            let Seg::Key(key) = last else {
                return Err(OpError::Unsafe(last.clone()));
            };
            let mut entries: Vec<(std::rc::Rc<str>, JsonValue)> = object
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            let position = entries.iter().position(|(name, _)| &**name == key.as_str());
            match op {
                Op::Set(_, value) => match position {
                    Some(index) => entries[index].1 = value.clone(),
                    // A new key goes last, as an assignment on a plain object does.
                    None => entries.push((std::rc::Rc::from(key.as_str()), value.clone())),
                },
                Op::Delete(_) => {
                    // Deleting an absent member is a no-op, as `delete parent[key]` is.
                    if let Some(index) = position {
                        entries.remove(index);
                    }
                }
                Op::Append(_, text) => {
                    let Some(index) = position else {
                        return Err(OpError::Path(vec![last.clone()]));
                    };
                    let JsonValue::String(current) = &entries[index].1 else {
                        return Err(OpError::Path(vec![last.clone()]));
                    };
                    entries[index].1 = JsonValue::string(format!("{current}{text}"));
                }
                Op::Trim(_, count) => {
                    let Some(index) = position else {
                        return Err(OpError::Path(vec![last.clone()]));
                    };
                    let JsonValue::String(current) = &entries[index].1 else {
                        return Err(OpError::Path(vec![last.clone()]));
                    };
                    entries[index].1 = JsonValue::string(trim(current, *count));
                }
                _ => return Err(OpError::Shape(format!("{} is no member op", op.verb()))),
            }
            Ok(JsonValue::object(entries))
        }
        _ => Err(OpError::Path(Vec::new())),
    }
}

/// `text` without its first `count` code units.
///
/// `String.prototype.slice(count)` counts UTF-16 code units, and a path's trim count is always a length the
/// tracker measured in code units. A cut that would split a surrogate pair takes the whole character, so
/// the result is a valid string where JavaScript's would hold a lone surrogate: the rule
/// `data::js::slice_units` states for all text.
fn trim(text: &str, count: u64) -> String {
    crate::data::js::slice_units(text, count as usize, crate::data::js::code_units(text))
}

/// The value at `path`, copied.
fn resolve(root: &JsonValue, path: &[Seg]) -> Result<JsonValue, OpError> {
    let mut current = root;
    for segment in path {
        current = match (current, segment) {
            (JsonValue::Object(object), Seg::Key(key)) => object
                .get(key)
                .ok_or_else(|| OpError::Path(path.to_vec()))?,
            (JsonValue::Array(items), Seg::Index(index)) => items
                .get(*index as usize)
                .ok_or_else(|| OpError::Path(path.to_vec()))?,
            _ => return Err(OpError::Path(path.to_vec())),
        };
    }
    Ok(current.clone())
}

/// The array at `path`, copied.
fn resolve_array(root: &JsonValue, path: &[Seg]) -> Result<Vec<JsonValue>, OpError> {
    match resolve(root, path)? {
        JsonValue::Array(items) => Ok(items.as_ref().clone()),
        _ => Err(OpError::Path(path.to_vec())),
    }
}

/// The path's container and its last segment: `s`, `d`, `a` and `t` need a non-empty path.
fn split_last(path: &[Seg]) -> Result<(&[Seg], &Seg), OpError> {
    match path.split_last() {
        Some((last, container)) => Ok((container, last)),
        None => Err(OpError::Shape(
            "s, d, a and t cannot target the root".into(),
        )),
    }
}

/// `root` with the value at `path` replaced by `value`, rebuilding the containers on the path.
fn set_at(root: &JsonValue, path: &[Seg], value: JsonValue) -> Result<JsonValue, OpError> {
    let Some((last, container)) = path.split_last() else {
        return Ok(value);
    };
    match (root, last) {
        (JsonValue::Object(object), Seg::Key(key)) => {
            let mut entries: Vec<(std::rc::Rc<str>, JsonValue)> = object
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            let position = entries
                .iter()
                .position(|(name, _)| &**name == key.as_str())
                .ok_or_else(|| OpError::Path(path.to_vec()))?;
            entries[position].1 = set_at(&entries[position].1, container, value)?;
            Ok(JsonValue::object(entries))
        }
        (JsonValue::Array(items), Seg::Index(index)) => {
            let mut items = items.as_ref().clone();
            let index = *index as usize;
            if index >= items.len() {
                return Err(OpError::Path(path.to_vec()));
            }
            items[index] = set_at(&items[index], container, value)?;
            Ok(JsonValue::array(items))
        }
        _ => Err(OpError::Path(path.to_vec())),
    }
}

/// Whether `permutation` is a bijection on `0..len`.
fn is_permutation(permutation: &[u64]) -> bool {
    let mut seen = BTreeSet::new();
    permutation
        .iter()
        .all(|index| (*index as usize) < permutation.len() && seen.insert(*index))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> Seg {
        Seg::Key(name.to_string())
    }

    fn index(value: u64) -> Seg {
        Seg::Index(value)
    }

    fn object(entries: Vec<(&str, JsonValue)>) -> JsonValue {
        JsonValue::object(entries)
    }

    #[test]
    fn a_set_creates_a_key_at_the_end_and_a_deep_set_into_an_object_rebuilds_the_path() {
        let root = object(vec![(
            "a",
            JsonValue::object(vec![("x", JsonValue::number(1.0))]),
        )]);
        let ops = vec![
            Op::Set(vec![key("b")], JsonValue::string("x")),
            Op::Set(vec![key("a"), key("deep")], JsonValue::Bool(true)),
        ];
        let applied = apply(&root, &ops).unwrap();
        assert_eq!(
            dpi_schema::json::stringify(&applied),
            r#"{"a":{"x":1,"deep":true},"b":"x"}"#
        );
    }

    #[test]
    fn a_deep_set_through_a_scalar_is_unresolvable_and_through_a_missing_key_too() {
        // The original resolves the parent path first, so a set cannot turn a scalar into an object, nor
        // create an intermediate one.
        let root = object(vec![("a", JsonValue::number(1.0))]);
        assert!(matches!(
            apply(
                &root,
                &[Op::Set(vec![key("a"), key("deep")], JsonValue::Bool(true))]
            ),
            Err(OpError::Path(_))
        ));
        let empty = object(Vec::new());
        assert!(matches!(
            apply(
                &empty,
                &[Op::Set(vec![key("a"), key("b")], JsonValue::number(1.0))]
            ),
            Err(OpError::Path(_))
        ));
    }

    #[test]
    fn an_array_index_may_append_exactly_one_past_the_end() {
        let root = JsonValue::array([JsonValue::number(1.0)]);
        let appended = apply(&root, &[Op::Set(vec![index(1)], JsonValue::number(2.0))]).unwrap();
        assert_eq!(appended.items().len(), 2);
        let beyond = apply(&root, &[Op::Set(vec![index(2)], JsonValue::number(3.0))]);
        assert_eq!(beyond, Err(OpError::Unsafe(index(2))));
    }

    #[test]
    fn a_trim_counts_code_units_and_never_splits_a_character() {
        // `"a\u{1F600}b".slice(3)` is `"b"`: the count is code units, and the pair starts at unit 1.
        assert_eq!(trim("a\u{1F600}b", 3), "b");
        assert_eq!(trim("a\u{1F600}b", 1), "\u{1F600}b");
        assert_eq!(trim("a\u{1F600}b", 0), "a\u{1F600}b");
        assert_eq!(trim("hello", 5), "");
    }

    #[test]
    fn an_append_and_a_trim_change_a_string_in_place() {
        let root = object(vec![("text", JsonValue::string("hello"))]);
        let appended = apply(&root, &[Op::Append(vec![key("text")], " world".into())]).unwrap();
        assert_eq!(
            appended.get("text").and_then(JsonValue::as_str),
            Some("hello world")
        );
        let trimmed = apply(&appended, &[Op::Trim(vec![key("text")], 6)]).unwrap();
        assert_eq!(
            trimmed.get("text").and_then(JsonValue::as_str),
            Some("world")
        );
    }

    #[test]
    fn a_patch_splices_and_a_move_reorders() {
        let root = object(vec![(
            "list",
            JsonValue::array([JsonValue::string("a"), JsonValue::string("b")]),
        )]);
        let patched = apply(
            &root,
            &[Op::Patch {
                path: vec![key("list")],
                index: 1,
                delete: 1,
                items: vec![JsonValue::string("c"), JsonValue::string("d")],
            }],
        )
        .unwrap();
        assert_eq!(
            dpi_schema::json::stringify(&patched),
            r#"{"list":["a","c","d"]}"#
        );
        let moved = apply(
            &patched,
            &[Op::Move {
                path: vec![key("list")],
                permutation: vec![2, 0, 1],
            }],
        )
        .unwrap();
        assert_eq!(
            dpi_schema::json::stringify(&moved),
            r#"{"list":["d","a","c"]}"#
        );
    }

    #[test]
    fn a_permutation_that_is_no_bijection_is_refused() {
        let root = JsonValue::array([JsonValue::number(1.0), JsonValue::number(2.0)]);
        let error = apply(
            &root,
            &[Op::Move {
                path: Vec::new(),
                permutation: vec![0, 0],
            }],
        );
        assert!(matches!(error, Err(OpError::Path(_))));
    }

    #[test]
    fn a_prototype_segment_is_refused_on_every_path() {
        let root = object(Vec::new());
        let error = apply(
            &root,
            &[Op::Set(
                vec![key("__proto__"), key("isAdmin")],
                JsonValue::Bool(true),
            )],
        );
        assert_eq!(error, Err(OpError::Unsafe(key("__proto__"))));
    }

    #[test]
    fn a_replacement_hands_its_value_over_and_a_batch_may_start_with_one() {
        let root = object(vec![("a", JsonValue::number(1.0))]);
        let ops = vec![
            Op::Replace(JsonValue::array([JsonValue::string("x")])),
            Op::Append(vec![index(0)], "y".into()),
        ];
        assert!(is_base(&ops));
        let applied = apply(&root, &ops).unwrap();
        assert_eq!(dpi_schema::json::stringify(&applied), r#"["xy"]"#);
    }

    #[test]
    fn deleting_an_absent_object_member_is_no_op_and_an_absent_array_element_fails() {
        let root = object(vec![("a", JsonValue::number(1.0))]);
        let applied = apply(&root, &[Op::Delete(vec![key("gone")])]).unwrap();
        assert_eq!(applied, root);
        let array = JsonValue::array([JsonValue::number(1.0)]);
        // Index 4 is past the end by more than one, which the original refuses as an unsafe segment before
        // it reads the element; index 1 is a valid position holding nothing, which is a path error.
        assert!(matches!(
            apply(&array, &[Op::Delete(vec![index(4)])]),
            Err(OpError::Unsafe(_))
        ));
        assert!(matches!(
            apply(&array, &[Op::Delete(vec![index(1)])]),
            Err(OpError::Path(_))
        ));
    }

    #[test]
    fn the_root_path_keeps_s_d_a_and_t_out() {
        let root = object(Vec::new());
        assert!(matches!(
            apply(&root, &[Op::Set(Vec::new(), JsonValue::Null)]),
            Err(OpError::Shape(_))
        ));
    }

    #[test]
    fn an_op_writes_the_originals_tuple() {
        let op = Op::Set(vec![key("a"), index(2)], JsonValue::number(1.0));
        assert_eq!(op.verb(), "s");
        assert_eq!(
            dpi_schema::json::stringify(&op.to_json()),
            r#"["s",["a",2],1]"#
        );
    }
}
