// Principals: the app's caller identities, and the keys Chord derives from them.
//
// A principal is plain JSON with a `kind` field (design §4). Chord never persists it, and it is
// unversioned: links stamp it, the app types it, and objects are kept per principal key.
//
// The key is part of an object's identity: the principal's canonical JSON, or an app's own function.
// Both are cached per principal object, which the original does with a `WeakMap`; every cache here
// keeps a `Weak` handle, so a live principal never retains an entry and an entry never retains a
// principal.
//
// Canonical text itself lives in `canonical.rs`; the field-by-field comparison the hot path uses lives
// in `plain_json.rs`. This module is the principal and its key.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use dpi_schema::Object as JsonObject;
use dpi_schema::Value as JsonValue;

use crate::context::Context;
use crate::data::errors::{ChordError, InvalidReason};

/// An app's principal: plain JSON with a `kind`. Chord never persists it.
#[derive(Clone, Debug, PartialEq)]
// A principal is plain JSON, whose numbers are not `Eq`.
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct Principal(Rc<JsonObject>);

impl Principal {
    /// A principal from an object. Use [`Principal::from_json`] when the shape is not already known.
    pub fn new(object: JsonObject) -> Principal {
        Principal(Rc::new(object))
    }

    /// A principal from a JSON value: `Err` when it is not an object with a `kind` string.
    ///
    /// The original's type says `{ kind: string }` and nothing checks it, because TypeScript callers
    /// are typed. A principal that arrives over a link is JSON, so the shape is checked where it
    /// enters.
    pub fn from_json(value: &JsonValue) -> Result<Principal, ChordError> {
        let JsonValue::Object(object) = value else {
            return Err(ChordError::invalid(
                InvalidReason::Args,
                "a principal is an object with a kind",
                None,
            ));
        };
        match object.get("kind") {
            Some(JsonValue::String(_)) => Ok(Principal(Rc::clone(object))),
            _ => Err(ChordError::invalid(
                InvalidReason::Args,
                "a principal has a string kind",
                None,
            )),
        }
    }

    /// The principal's `kind`.
    pub fn kind(&self) -> Option<&str> {
        self.0.get("kind").and_then(JsonValue::as_str)
    }

    /// A field of the principal, as JSON.
    pub fn field(&self, name: &str) -> Option<&JsonValue> {
        self.0.get(name)
    }

    /// The principal as JSON.
    pub fn as_json(&self) -> JsonValue {
        JsonValue::Object(Rc::clone(&self.0))
    }

    /// The principal's object, for a caller that reads its fields.
    pub fn object(&self) -> &Rc<JsonObject> {
        &self.0
    }
}

/// An app's own principal key; it must be the same function on every host.
///
/// The original's `PrincipalKeyFunction<P>`: the principal is not generic here, because an app's
/// principal type is a Rust type of its own and the key function reads the JSON every host agrees on.
pub type PrincipalKeyFunction = Rc<dyn Fn(&Principal) -> String>;

/// The key of a principal: its canonical JSON, or `custom(principal)`.
///
/// Cached per principal object, and a custom key's cache is kept per function, so a live principal
/// never retains a dropped function.
pub fn principal_key(
    principal: &Principal,
    context: &Context,
    custom: Option<&PrincipalKeyFunction>,
) -> String {
    match custom {
        None => DEFAULT_KEYS.with(|cache| cache.key(principal, context)),
        Some(function) => CUSTOM_KEYS.with(|cache| cache.key(function, principal)),
    }
}

thread_local! {
    /// The keys of live principals under the default key.
    static DEFAULT_KEYS: DefaultKeyCache = const { DefaultKeyCache::new() };
    /// The keys of live principals under each live app function.
    static CUSTOM_KEYS: CustomKeyCaches = const { CustomKeyCaches::new() };
    /// The wire text of live principals.
    static PRINCIPAL_JSON: RefCell<Vec<(Weak<JsonObject>, Rc<str>)>> = const { RefCell::new(Vec::new()) };
}

/// The default key cache: canonical JSON per live principal.
struct DefaultKeyCache {
    entries: RefCell<Vec<(Weak<JsonObject>, String)>>,
}

impl DefaultKeyCache {
    const fn new() -> DefaultKeyCache {
        DefaultKeyCache {
            entries: RefCell::new(Vec::new()),
        }
    }

    fn key(&self, principal: &Principal, context: &Context) -> String {
        let mut entries = self.entries.borrow_mut();
        let id = principal_id(&principal.0);
        if let Some((owner, key)) = entries.iter().find(|(owner, _)| {
            owner.as_ptr() as *const () as usize == id && owner.strong_count() > 0
        }) {
            let _ = owner;
            return key.clone();
        }
        let key = crate::data::canonical::canonical_json(&principal.as_json(), context);
        entries.retain(|(owner, _)| owner.strong_count() > 0);
        entries.push((Rc::downgrade(&principal.0), key.clone()));
        key
    }

    /// The number of live principals the cache holds: the eviction tests' view.
    fn prune(&self) -> usize {
        let mut entries = self.entries.borrow_mut();
        entries.retain(|(owner, _)| owner.strong_count() > 0);
        entries.len()
    }
}

/// One function's cache: its principals' keys, by principal address.
struct FunctionCache {
    function: Weak<dyn Fn(&Principal) -> String>,
    keys: HashMap<usize, (Weak<JsonObject>, String)>,
}

/// The per-function caches, one per live custom key function.
struct CustomKeyCaches {
    entries: RefCell<Vec<FunctionCache>>,
}

impl CustomKeyCaches {
    const fn new() -> CustomKeyCaches {
        CustomKeyCaches {
            entries: RefCell::new(Vec::new()),
        }
    }

    fn key(&self, function: &PrincipalKeyFunction, principal: &Principal) -> String {
        let id = principal_id(&principal.0);
        let mut entries = self.entries.borrow_mut();
        let index = entries.iter().position(|entry| {
            entry
                .function
                .upgrade()
                .is_some_and(|live| Rc::ptr_eq(&live, function))
        });
        let index = match index {
            Some(index) => index,
            None => {
                entries.retain(|entry| entry.function.strong_count() > 0);
                entries.push(FunctionCache {
                    function: Rc::downgrade(function),
                    keys: HashMap::new(),
                });
                entries.len() - 1
            }
        };
        let cache = &mut entries[index];
        cache.keys.retain(|_, (owner, _)| owner.strong_count() > 0);
        if let Some((_, key)) = cache.keys.get(&id) {
            return key.clone();
        }
        let key = function(principal);
        cache
            .keys
            .insert(id, (Rc::downgrade(&principal.0), key.clone()));
        key
    }

    /// The number of live functions with a cache: the eviction tests' view.
    fn prune(&self) -> usize {
        let mut entries = self.entries.borrow_mut();
        entries.retain(|entry| entry.function.strong_count() > 0);
        entries.len()
    }
}

fn principal_id(object: &Rc<JsonObject>) -> usize {
    Rc::as_ptr(object) as *const () as usize
}

/// A principal's own JSON, as the wire carries it: its fields in insertion order.
///
/// Two principals give the same text only when they serialize equally. Cached per principal object,
/// one walk counted per object; the text is the caller part of a hold's sharing key (design §7).
pub fn principal_json(principal: &Principal, context: &Context) -> Rc<str> {
    PRINCIPAL_JSON.with(|cache| {
        let mut entries = cache.borrow_mut();
        let id = principal_id(&principal.0);
        if let Some((owner, text)) = entries.iter().find(|(owner, _)| {
            owner.as_ptr() as *const () as usize == id && owner.strong_count() > 0
        }) {
            let _ = owner;
            return Rc::clone(text);
        }
        crate::metrics::count_walk(context, 1);
        let text: Rc<str> = Rc::from(dpi_schema::json::stringify(&principal.as_json()));
        entries.retain(|(owner, _)| owner.strong_count() > 0);
        entries.push((Rc::downgrade(&principal.0), Rc::clone(&text)));
        text
    })
}

/// Whether `principal` is `other`: the same default key, each computed once per principal object.
///
/// `None` (no principal) is never `other`, which is what a client host's local calls have.
pub fn same_principal(principal: Option<&Principal>, other: &Principal, context: &Context) -> bool {
    principal.is_some_and(|principal| {
        principal_key(principal, context, None) == principal_key(other, context, None)
    })
}

/// Drops the key caches' entries of collected principals and functions; the number of entries that
/// remain. For the eviction tests: nothing in the library calls it.
#[doc(hidden)]
pub fn prune_caches() -> (usize, usize, usize) {
    (
        DEFAULT_KEYS.with(DefaultKeyCache::prune),
        CUSTOM_KEYS.with(CustomKeyCaches::prune),
        PRINCIPAL_JSON.with(|cache| {
            let mut entries = cache.borrow_mut();
            entries.retain(|(owner, _)| owner.strong_count() > 0);
            entries.len()
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::data::canonical::canonical_json;

    fn principal(entries: [(&str, JsonValue); 2]) -> Principal {
        Principal::new(
            std::rc::Rc::try_unwrap(match JsonValue::object(entries) {
                JsonValue::Object(object) => object,
                _ => unreachable!("object() makes an object"),
            })
            .unwrap_or_else(|shared| (*shared).clone()),
        )
    }

    #[test]
    fn the_default_key_is_the_canonical_json() {
        let guest = principal([
            ("kind", JsonValue::string("guest")),
            ("session", JsonValue::string("S1")),
        ]);
        let context = background_context();
        assert_eq!(
            principal_key(&guest, &context, None),
            canonical_json(&guest.as_json(), &context)
        );
        assert_eq!(
            principal_key(&guest, &context, None),
            r#"{"kind":"guest","session":"S1"}"#
        );
    }

    #[test]
    fn equal_principals_in_other_orders_have_the_same_key() {
        let first = principal([
            ("kind", JsonValue::string("guest")),
            ("session", JsonValue::string("S1")),
        ]);
        let second = principal([
            ("session", JsonValue::string("S1")),
            ("kind", JsonValue::string("guest")),
        ]);
        let context = background_context();
        assert_eq!(
            principal_key(&first, &context, None),
            principal_key(&second, &context, None)
        );
    }

    #[test]
    fn a_custom_key_is_the_apps_function() {
        let guest = principal([
            ("kind", JsonValue::string("guest")),
            ("session", JsonValue::string("S1")),
        ]);
        let function: PrincipalKeyFunction =
            Rc::new(|principal: &Principal| format!("app|{}", principal.kind().unwrap_or("none")));
        assert_eq!(
            principal_key(&guest, &background_context(), Some(&function)),
            "app|guest"
        );
    }

    #[test]
    fn a_key_is_computed_once_per_principal_and_the_cache_does_not_hold_it() {
        let context = background_context();
        let guest = principal([
            ("kind", JsonValue::string("guest")),
            ("session", JsonValue::string("S1")),
        ]);
        let first = principal_key(&guest, &context, None);
        let second = principal_key(&guest, &context, None);
        assert_eq!(first, second);
        assert!(prune_caches().0 >= 1);
        drop(guest);
        assert_eq!(prune_caches().0, 0);
    }

    #[test]
    fn the_wire_text_keeps_insertion_order_and_goes_with_the_principal() {
        let guest = principal([
            ("session", JsonValue::string("S1")),
            ("kind", JsonValue::string("guest")),
        ]);
        let context = background_context();
        assert_eq!(
            &*principal_json(&guest, &context),
            r#"{"session":"S1","kind":"guest"}"#
        );
        drop(guest);
        assert_eq!(prune_caches().2, 0);
    }

    #[test]
    fn a_principal_is_checked_where_it_enters() {
        let good = principal([
            ("kind", JsonValue::string("owner")),
            ("access", JsonValue::string("local")),
        ]);
        assert_eq!(Principal::from_json(&good.as_json()).unwrap(), good);
        assert!(Principal::from_json(&JsonValue::number(1.0)).is_err());
        let no_kind = JsonValue::object([("x", JsonValue::string("y"))]);
        assert!(Principal::from_json(&no_kind).is_err());
    }

    #[test]
    fn same_principal_compares_by_key_and_no_principal_is_none() {
        let context = background_context();
        let first = principal([
            ("kind", JsonValue::string("guest")),
            ("session", JsonValue::string("S1")),
        ]);
        let second = principal([
            ("session", JsonValue::string("S1")),
            ("kind", JsonValue::string("guest")),
        ]);
        assert!(same_principal(Some(&first), &second, &context));
        assert!(!same_principal(None, &second, &context));
    }
}
