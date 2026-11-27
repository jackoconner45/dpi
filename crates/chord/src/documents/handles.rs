// Document handles: what `self.state(definition)` returns, one per attempt and definition, a thin view
// of its object's slot bound to the attempt's seal token and the definition's version.
//
// The original is `src/documents/handles.ts`. Its handle holds the slot object; a Rust handle holds
// the definition's name and the object's identity ([`Core`]), and every call resolves the slot through
// the [`Documents`] it is passed. That is the same thin view, and it keeps a handle usable across the
// borrows a transaction needs: `value` reads, `change` and `retire` open a transaction under the
// handle's token.
//
// Not ported: `at(key)`, the factory's pin of a keyed document (it belongs to the attempt that
// declares it), and `watch`'s Promise, which a synchronous port does not need.

use std::rc::Rc;

use pi_schema::Value as JsonValue;

use crate::context::Context;
use crate::delta::Draft;
use crate::documents::address_source::WatchHandle;
use crate::documents::documents::{Core, Documents};
use crate::documents::error::DocumentError;
use crate::documents::fence::SealToken;

/// A singleton document's handle: a document that always has a value (`initial()` until written, and
/// after a retire).
#[derive(Clone)]
pub struct SingletonHandle {
    core: Rc<Core>,
    name: String,
    token: SealToken,
    version: u32,
}

impl SingletonHandle {
    /// A handle of `name`, bound to `token` and `version`.
    pub(crate) fn new(
        core: Rc<Core>,
        name: impl Into<String>,
        token: SealToken,
        version: u32,
    ) -> SingletonHandle {
        SingletonHandle {
            core,
            name: name.into(),
            token,
            version,
        }
    }

    /// The definition's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The token the handle's transactions run under.
    pub fn token(&self) -> &SealToken {
        &self.token
    }

    /// The definition version the handle was declared with.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// The object this handle belongs to, for the transaction's ownership check.
    pub(crate) fn core(&self) -> &Rc<Core> {
        &self.core
    }

    /// The document's value: `initial()` while it is absent.
    pub fn value(&self, documents: &Documents) -> Result<JsonValue, DocumentError> {
        documents.singleton(&self.name, self.version)?.value()
    }

    /// A watch of the document, starting at its value; a retirement arrives with the `retired` flag.
    pub fn watch(
        &self,
        documents: &Documents,
        context: &Context,
    ) -> Result<WatchHandle, DocumentError> {
        documents
            .singleton(&self.name, self.version)?
            .watch(context)
    }

    /// One transaction that drafts the document and passes the draft to `run`.
    pub fn change<R>(
        &self,
        documents: &mut Documents,
        context: &Context,
        run: impl FnOnce(&mut Draft) -> Result<R, DocumentError>,
    ) -> Result<R, DocumentError> {
        documents.tx(&self.token, context, |tx| {
            let draft = tx.draft(self)?;
            run(draft)
        })
    }

    /// One transaction that retires the document: back to `initial()`.
    pub fn retire(
        &self,
        documents: &mut Documents,
        context: &Context,
    ) -> Result<(), DocumentError> {
        documents.tx(&self.token, context, |tx| tx.retire(self))
    }
}

/// Keyed documents' handle: many per object, by `Key`: a string, or an address of the host kind the
/// definition is keyed by (stored by its key).
#[derive(Clone)]
pub struct KeyedHandle {
    core: Rc<Core>,
    name: String,
    token: SealToken,
    version: u32,
}

impl KeyedHandle {
    /// A handle of `name`, bound to `token` and `version`.
    pub(crate) fn new(
        core: Rc<Core>,
        name: impl Into<String>,
        token: SealToken,
        version: u32,
    ) -> KeyedHandle {
        KeyedHandle {
            core,
            name: name.into(),
            token,
            version,
        }
    }

    /// The definition's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The token the handle's transactions run under.
    pub fn token(&self) -> &SealToken {
        &self.token
    }

    /// The definition version the handle was declared with.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// The object this handle belongs to, for the transaction's ownership check.
    pub(crate) fn core(&self) -> &Rc<Core> {
        &self.core
    }

    /// The key of `key`: a string as it is, or an address of the definition's host kind by its
    /// computed key. A trust boundary: anything else is `invalid/args`, and the store's text rules are
    /// applied here, as the original applies them at every entry point.
    pub fn key_of(&self, documents: &Documents, key: &JsonValue) -> Result<String, DocumentError> {
        documents.keyed(&self.name, self.version)?.key_of(key)
    }

    /// `key` as the slot and the store keep it.
    fn stored_key(&self, documents: &Documents, key: &JsonValue) -> Result<String, DocumentError> {
        documents.keyed(&self.name, self.version)?.resolve_key(key)
    }

    /// The document's value, `None` when it is absent.
    pub fn get(
        &self,
        documents: &mut Documents,
        key: &JsonValue,
        context: &Context,
    ) -> Result<Option<JsonValue>, DocumentError> {
        let key = self.stored_key(documents, key)?;
        documents
            .keyed_mut(&self.name, self.version)?
            .value(&key, context)
    }

    /// The present keys in code point order: a host-keyed definition's decoded into addresses.
    pub fn keys(
        &self,
        documents: &Documents,
        context: &Context,
    ) -> Result<Vec<JsonValue>, DocumentError> {
        let slot = documents.keyed(&self.name, self.version)?;
        let keys = slot.keys(context)?;
        match slot.definition().current().host() {
            None => Ok(keys.into_iter().map(JsonValue::string).collect()),
            Some(kind) => Ok(keys
                .into_iter()
                .map(|key| {
                    kind.address_of_key(&key)
                        .map(|address| address.to_json())
                        .unwrap_or_else(|_| JsonValue::string(key))
                })
                .collect()),
        }
    }

    /// A watch of the document at `key`, `None` when it is absent.
    pub fn watch(
        &self,
        documents: &mut Documents,
        key: &JsonValue,
        context: &Context,
    ) -> Result<Option<WatchHandle>, DocumentError> {
        let key = self.stored_key(documents, key)?;
        documents
            .keyed_mut(&self.name, self.version)?
            .watch(&key, context)
    }

    /// One transaction that drafts the document at `key` and passes the draft to `run`.
    pub fn change<R>(
        &self,
        documents: &mut Documents,
        key: &JsonValue,
        context: &Context,
        run: impl FnOnce(&mut Draft) -> Result<R, DocumentError>,
    ) -> Result<R, DocumentError> {
        documents.tx(&self.token, context, |tx| {
            let draft = tx.draft_keyed(self, key)?;
            run(draft)
        })
    }

    /// One transaction that retires the document at `key` (a no-op when it is absent).
    pub fn retire(
        &self,
        documents: &mut Documents,
        key: &JsonValue,
        context: &Context,
    ) -> Result<(), DocumentError> {
        documents.tx(&self.token, context, |tx| tx.retire_keyed(self, key))
    }
}

/// The handle `declare` returns: a singleton's or a keyed one.
#[derive(Clone, Debug)]
pub enum Handle {
    /// One document per object.
    Singleton(SingletonHandle),
    /// Many documents per object, by key.
    Keyed(KeyedHandle),
}

impl Handle {
    /// The definition's name.
    pub fn name(&self) -> &str {
        match self {
            Handle::Singleton(handle) => handle.name(),
            Handle::Keyed(handle) => handle.name(),
        }
    }

    /// The token the handle's transactions run under.
    pub fn token(&self) -> &SealToken {
        match self {
            Handle::Singleton(handle) => handle.token(),
            Handle::Keyed(handle) => handle.token(),
        }
    }

    /// The definition version the handle was declared with.
    pub fn version(&self) -> u32 {
        match self {
            Handle::Singleton(handle) => handle.version(),
            Handle::Keyed(handle) => handle.version(),
        }
    }

    /// The singleton handle, when this is one.
    pub fn as_singleton(&self) -> Option<&SingletonHandle> {
        match self {
            Handle::Singleton(handle) => Some(handle),
            Handle::Keyed(_) => None,
        }
    }

    /// The keyed handle, when this is one.
    pub fn as_keyed(&self) -> Option<&KeyedHandle> {
        match self {
            Handle::Singleton(_) => None,
            Handle::Keyed(handle) => Some(handle),
        }
    }
}

impl std::fmt::Debug for SingletonHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SingletonHandle")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("sealed", &self.token.sealed())
            .finish()
    }
}

impl std::fmt::Debug for KeyedHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("KeyedHandle")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("sealed", &self.token.sealed())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::contracts::schema::{num, obj};
    use crate::delta::Seg;
    use crate::documents::definition::{StateOptions, define_state};
    use crate::documents::documents::Documents;
    use pi_schema::Value as JsonValue;

    fn counter() -> Rc<crate::documents::definition::StateDefinition> {
        define_state(
            "counter",
            StateOptions::new(obj([("count", num())]), 1, || {
                JsonValue::object([(Rc::from("count"), JsonValue::number(0.0))])
            }),
        )
        .expect("declared")
    }

    #[test]
    fn a_handle_carries_its_name_version_and_token_and_its_writes_reach_its_slot() {
        let context = background_context();
        let mut documents = Documents::new("test");
        let token = SealToken::new();
        let handle = documents.declare(counter(), &token).expect("declared");
        documents.hydrate(&[counter()], &context).expect("hydrated");
        let Handle::Singleton(handle) = handle else {
            panic!("singleton");
        };
        assert_eq!(handle.name(), "counter");
        assert_eq!(handle.version(), 1);
        assert!(!handle.token().sealed());
        assert_eq!(
            pi_schema::json::stringify(&handle.value(&documents).expect("value")),
            "{\"count\":0}"
        );
        handle
            .change(&mut documents, &context, |draft| {
                draft
                    .set(&[Seg::Key("count".to_string())], JsonValue::number(2.0))
                    .map_err(DocumentError::from)
            })
            .expect("change");
        assert_eq!(
            pi_schema::json::stringify(&handle.value(&documents).expect("value")),
            "{\"count\":2}"
        );
        // Retiring it reads `initial()` again.
        handle.retire(&mut documents, &context).expect("retire");
        assert_eq!(
            pi_schema::json::stringify(&handle.value(&documents).expect("value")),
            "{\"count\":0}"
        );
    }

    #[test]
    fn a_value_read_does_not_need_a_mutable_object_but_a_change_does() {
        // The split is the design's: reads go to the slot, writes take the transaction.
        let context = background_context();
        let mut documents = Documents::new("test");
        let token = SealToken::new();
        let Handle::Singleton(handle) = documents.declare(counter(), &token).expect("declared")
        else {
            panic!("singleton");
        };
        documents.hydrate(&[counter()], &context).expect("hydrated");
        assert!(handle.value(&documents).is_ok());
        // The handle's `core` is the object's own, which is what the transaction checks.
        assert!(Rc::ptr_eq(handle.core(), documents.core()));
    }
}
