// Differential tests for the documents layer against the original TypeScript package.
//
// The fixture is produced by `tools/suites/chord_documents.mjs`, which imports the real
// `packages/chord/src/documents` under Node 26, opens a real `Documents` (its own batch, no store),
// watches the documents a script names and runs scripted transactions. Every step records the
// addresses' presence, value and revision, the frames the watches got, the commit's counts and the
// error it threw. Nothing in it was written by hand.
//
// Each script is replayed here step by step and every recorded field is compared, so a disagreement
// names the script and the step rather than only "differs".
//
// Regenerate (from `packages/chord`, whose `node_modules` resolves `@earendil-works/pi-schema`):
//
//   node --conditions=source /home/malachi/rust-dpi/tools/suites/chord_documents.mjs \
//     > /home/malachi/rust-dpi/crates/chord/tests/fixtures/chord_documents.json

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use chord::context::{Context, background_context};
use chord::contracts::host_kind::HostKind;
use chord::contracts::schema::{Schema, str as schema_str};
use chord::delta::{Draft, Seg};
use chord::documents::{
    CommitCounts, DocumentError, Documents, Handle, KeyedHandle, SealToken, StateDefinition,
    StateOptions, WatchHandle, define_state,
};
use chord::json::JsonValue;
use chord::watch::WatchCall;
use serde_json::{Value as Json, json};

fn fixture() -> Json {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/chord_documents.json"
    );
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// A fixture value as Chord's JSON value type.
///
/// The fixture carries every document value, initial value and write payload as `JSON.stringify`
/// text, because a `serde_json` object is a sorted map: reading it back as a value would decide
/// JavaScript property order by key name, and a document's order is what its ops depend on.
fn value(json: &Json) -> JsonValue {
    let text = match json {
        Json::String(text) => text.clone(),
        other => serde_json::to_string(other).expect("the fixture is JSON"),
    };
    dpi_schema::json::parse(&text).unwrap_or_else(|error| panic!("parse {text:?}: {error}"))
}

/// A JSON value as text, so a difference names both sides in one line.
fn text(value: &JsonValue) -> String {
    dpi_schema::json::stringify(value)
}

/// A plain JSON value from the fixture: keys are JSON values, not `JSON.stringify` text.
fn plain(json: &Json) -> JsonValue {
    dpi_schema::json::parse(&serde_json::to_string(json).expect("the fixture is JSON"))
        .unwrap_or_else(|error| panic!("parse {json}: {error}"))
}

/// A key from the fixture: `null` for a singleton's address, else the value a handle takes.
fn key_of(json: &Json) -> Option<JsonValue> {
    if json.is_null() {
        None
    } else {
        Some(plain(json))
    }
}

fn path_of(json: &Json) -> Vec<Seg> {
    json.as_array()
        .map(|segments| {
            segments
                .iter()
                .map(|segment| match segment.as_u64() {
                    Some(index) => Seg::Index(index),
                    None => Seg::Key(segment.as_str().expect("a key").to_string()),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn items(json: &Json) -> Vec<JsonValue> {
    json.as_array()
        .unwrap_or_else(|| panic!("items is an array: {json}"))
        .iter()
        .map(value)
        .collect()
}

/// Applies one fixture write to a draft.
fn write(draft: &mut Draft, step: &Json) -> Result<(), DocumentError> {
    let path = path_of(&step["path"]);
    let applied = match step["op"].as_str().expect("a write op") {
        "set" => draft.set(&path, value(&step["value"])),
        "delete" => draft.delete(&path),
        "push" => draft.push(&path, items(&step["items"])),
        "splice" => draft.splice(
            &path,
            step["start"].as_i64().expect("a start"),
            step["delete"].as_i64().expect("a delete count"),
            items(&step["items"]),
        ),
        other => panic!("unknown write op {other}"),
    };
    applied.map_err(DocumentError::from)
}

/// The named migration a fixture definition asks for: the same transform the suite runs.
fn migrate(name: &str, old: &JsonValue) -> JsonValue {
    match name {
        "n_to_count" => JsonValue::object([(
            Rc::from("count"),
            match old.get("n") {
                Some(JsonValue::Number(count)) => JsonValue::number(*count),
                _ => JsonValue::number(0.0),
            },
        )]),
        "rename_text" => JsonValue::object([(
            Rc::from("text"),
            match old.get("label") {
                Some(JsonValue::String(label)) => JsonValue::string(&**label),
                _ => JsonValue::string(""),
            },
        )]),
        other => panic!("unknown migration {other}"),
    }
}

/// Builds a definition from its fixture descriptor.
fn definition_of(descriptor: &Json, kinds: &HashMap<String, HostKind>) -> Rc<StateDefinition> {
    let name = descriptor["name"].as_str().expect("a name").to_string();
    let version = descriptor["version"].as_u64().expect("a version") as u32;
    let schema = Schema::from_value(value(&descriptor["schema"]));
    let initial = value(&descriptor["initial"]);
    let mut options = StateOptions::new(schema, version, move || initial.clone());
    if let Some(keyed) = descriptor["keyed"].as_str() {
        options = match keyed {
            "keys" => options.keyed(),
            kind => options.keyed_by(kinds[kind].clone()),
        };
    }
    if let Some(migration) = descriptor["migrate"].as_str().map(str::to_string) {
        options = options.migrate(move |old, _from, _context| Ok(migrate(&migration, old)));
    }
    define_state(&name, options).unwrap_or_else(|error| panic!("declare {name}: {error}"))
}

/// One recorded frame, as its watch's listener saw it.
#[derive(Clone, Debug)]
struct FrameRecord {
    address: String,
    key: Option<JsonValue>,
    ops: String,
    value: String,
    retired: bool,
}

/// The frames of one step's delivery, shared by every watch a script opened.
type Frames = Rc<RefCell<Vec<FrameRecord>>>;

fn json_error(error: &DocumentError) -> Json {
    json!({
        "code": error.code(),
        "reason": error.reason(),
        "kind": if error.code().is_some() { "chord" } else { "declaration" },
        "message": error.message(),
    })
}

/// One replay: the object the script drives, its handles, its watches and where frames land.
///
/// A struct rather than eight parameters, because every step needs all of them and none is optional
/// (the `context.rs` convention: required arguments, then the context, then optional ones).
struct Replay {
    documents: Documents,
    token: SealToken,
    handles: HashMap<String, Handle>,
    watched: Vec<WatchHandle>,
    frames: Frames,
}

fn json_key(key: &Option<JsonValue>) -> Json {
    match key {
        None => Json::Null,
        Some(key) => serde_json::from_str(&text(key)).expect("a key is JSON"),
    }
}

#[test]
fn the_documents_layer_reproduces_every_recorded_script() {
    let fixture = fixture();
    let context = background_context();
    let kinds: HashMap<String, HostKind> = fixture["kinds"]
        .as_array()
        .expect("kinds")
        .iter()
        .map(|kind| {
            let name = kind["name"].as_str().expect("a kind name").to_string();
            let fields: Vec<(String, Schema)> = kind["fields"]
                .as_array()
                .expect("fields")
                .iter()
                .map(|field| {
                    (
                        field["name"].as_str().expect("a field").to_string(),
                        schema_str(),
                    )
                })
                .collect();
            let declared = HostKind::declare(&name, fields).expect("a host kind");
            (name, declared)
        })
        .collect();
    let definitions: HashMap<String, Rc<StateDefinition>> = fixture["definitions"]
        .as_array()
        .expect("definitions")
        .iter()
        .map(|descriptor| {
            let id = descriptor["id"].as_str().expect("an id").to_string();
            (id, definition_of(descriptor, &kinds))
        })
        .collect();

    for script in fixture["scripts"].as_array().expect("scripts") {
        let script_name = script["name"].as_str().expect("a script name");
        let mut replay = Replay {
            documents: Documents::new("oracle"),
            token: SealToken::new(),
            handles: HashMap::new(),
            watched: Vec::new(),
            frames: Rc::new(RefCell::new(Vec::new())),
        };
        for id in script["declared"].as_array().expect("declared") {
            let id = id.as_str().expect("an id");
            let handle = replay
                .documents
                .declare(Rc::clone(&definitions[id]), &replay.token)
                .unwrap_or_else(|error| panic!("{script_name}: declare {id}: {error}"));
            replay.handles.insert(id.to_string(), handle);
        }
        let declared: Vec<Rc<StateDefinition>> = script["declared"]
            .as_array()
            .expect("declared")
            .iter()
            .map(|id| Rc::clone(&definitions[id.as_str().expect("an id")]))
            .collect();
        replay
            .documents
            .hydrate(&declared, &context)
            .unwrap_or_else(|error| panic!("{script_name}: hydrate: {error}"));
        for entry in script["watches"].as_array().expect("watches") {
            let id = entry["document"].as_str().expect("a document");
            let key = key_of(&entry["key"]);
            replay.open_watch(id, &key, &context);
        }

        for (index, step) in script["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .enumerate()
        {
            let mark = replay.frames.borrow().len();
            let mut record = json!({
                "step": step["kind"].as_str().expect("a step kind"),
                "result": Json::Null,
                "addresses": [],
                "frames": [],
                "stats": Json::Null,
                "error": Json::Null,
            });
            let outcome = replay.step(&context, &definitions, step);
            match outcome {
                Ok(result) => {
                    if let Some(result) = result {
                        record["result"] = result;
                    }
                    if let Some(counts) = counts_of(&replay.documents, step) {
                        record["stats"] = json!({
                            "documents": counts.documents,
                            "ops": counts.ops,
                        });
                    }
                }
                Err(error) => record["error"] = json_error(&error),
            }
            // Every watch delivers what the step queued, as the suite flushes one macrotask.
            for watch in replay.watched.iter() {
                watch.deliver();
            }
            let delivered: Vec<Json> = replay.frames.borrow()[mark..]
                .iter()
                .map(|frame| {
                    json!({
                        "address": frame.address,
                        "key": json_key(&frame.key),
                        "kind": "value",
                        "ops": frame.ops,
                        "value": frame.value,
                        "retired": frame.retired,
                    })
                })
                .collect();
            record["frames"] = Json::Array(delivered);
            record["addresses"] = replay.snapshot(script, &context);
            assert_eq!(
                record, script["records"][index],
                "{script_name}: step {index} ({}) differs",
                step["kind"]
            );
        }
    }
}

impl Replay {
    /// Opens a watch of `id`'s document (or of the document at `key`) whose frames land in
    /// `self.frames`.
    fn open_watch(&mut self, id: &str, key: &Option<JsonValue>, context: &Context) {
        let recorded = Rc::clone(&self.frames);
        let address = id.to_string();
        let listener_key = key.clone();
        #[allow(clippy::items_after_statements)]
        let listener = move |call: &WatchCall<JsonValue>, _context: &Context| {
            if let WatchCall::Value {
                value,
                ops,
                retired,
            } = call
            {
                recorded.borrow_mut().push(FrameRecord {
                    address: address.clone(),
                    key: listener_key.clone(),
                    ops: text(&JsonValue::array(
                        ops.iter()
                            .map(chord::delta::Op::to_json)
                            .collect::<Vec<_>>(),
                    )),
                    value: text(value),
                    retired: *retired,
                });
            }
            Ok(())
        };
        let handle = &self.handles[id];
        let watch = match (handle, key) {
            (Handle::Singleton(handle), None) => handle
                .watch(&self.documents, context)
                .expect("a singleton watch"),
            (Handle::Keyed(handle), Some(key)) => handle
                .watch(&mut self.documents, key, context)
                .expect("a keyed watch")
                .expect("a present key"),
            _ => panic!("a keyed handle needs a key and a singleton must not have one"),
        };
        watch.start(listener);
        self.watched.push(watch);
    }
}

impl Replay {
    /// The step's own result, when it has one.
    fn step(
        &mut self,
        context: &Context,
        definitions: &HashMap<String, Rc<StateDefinition>>,
        step: &Json,
    ) -> Result<Option<Json>, DocumentError> {
        let handles = &self.handles;
        match step["kind"].as_str().expect("a step kind") {
            "tx" => {
                self.documents.tx(&self.token, context, |tx| {
                    for change in step["changes"].as_array().expect("changes") {
                        let id = change["document"].as_str().expect("a document");
                        let key = key_of(&change["key"]);
                        let draft = match (&handles[id], &key) {
                            (Handle::Singleton(handle), None) => tx.draft(handle)?,
                            (Handle::Keyed(handle), Some(key)) => tx.draft_keyed(handle, key)?,
                            _ => panic!(
                                "a keyed handle needs a key and a singleton must not have one"
                            ),
                        };
                        for each in change["writes"]
                            .as_array()
                            .map(Vec::as_slice)
                            .unwrap_or(&[])
                        {
                            write(draft, each)?;
                        }
                    }
                    Ok(())
                })?;
                Ok(None)
            }
            "retire" => {
                self.documents.tx(&self.token, context, |tx| {
                    let id = step["document"].as_str().expect("a document");
                    let key = key_of(&step["key"]);
                    match (&handles[id], &key) {
                        (Handle::Singleton(handle), None) => tx.retire(handle),
                        (Handle::Keyed(handle), Some(key)) => tx.retire_keyed(handle, key),
                        _ => panic!("a keyed handle needs a key and a singleton must not have one"),
                    }
                })?;
                Ok(None)
            }
            "retireAndDraft" => {
                self.documents.tx(&self.token, context, |tx| {
                    let id = step["document"].as_str().expect("a document");
                    let key = key_of(&step["key"]);
                    let writes = step["writes"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    match (&handles[id], &key) {
                        (Handle::Singleton(handle), None) => {
                            tx.retire(handle)?;
                            let draft = tx.draft(handle)?;
                            for each in writes {
                                write(draft, each)?;
                            }
                        }
                        (Handle::Keyed(handle), Some(key)) => {
                            tx.retire_keyed(handle, key)?;
                            let draft = tx.draft_keyed(handle, key)?;
                            for each in writes {
                                write(draft, each)?;
                            }
                        }
                        _ => panic!("a keyed handle needs a key and a singleton must not have one"),
                    }
                    Ok(())
                })?;
                Ok(None)
            }
            "value" => {
                let id = step["document"].as_str().expect("a document");
                let key = key_of(&step["key"]);
                let documents = &mut self.documents;
                let read = match (&handles[id], &key) {
                    (Handle::Singleton(handle), None) => Some(handle.value(documents)?),
                    (Handle::Keyed(handle), Some(key)) => handle.get(documents, key, context)?,
                    _ => panic!("a keyed handle needs a key and a singleton must not have one"),
                };
                Ok(Some(json!({ "value": read.map(|value| text(&value)) })))
            }
            "keys" => {
                let id = step["document"].as_str().expect("a document");
                let keys = match &handles[id] {
                    Handle::Keyed(handle) => handle.keys(&self.documents, context)?,
                    Handle::Singleton(_) => panic!("a singleton has no keys"),
                };
                Ok(Some(json!({
                    "keys": keys
                        .iter()
                        .map(|key| serde_json::from_str(&text(key)).expect("a key is JSON"))
                        .collect::<Vec<Json>>(),
                })))
            }
            "keyOf" => {
                let id = step["document"].as_str().expect("a document");
                let key = plain(&step["key"]);
                let stored = match &handles[id] {
                    Handle::Keyed(handle) => handle.key_of(&self.documents, &key)?,
                    Handle::Singleton(_) => panic!("a singleton has no key of its own"),
                };
                Ok(Some(json!({ "key": stored })))
            }
            "declare" => {
                let id = step["definition"].as_str().expect("a definition");
                let handle = self
                    .documents
                    .declare(Rc::clone(&definitions[id]), &self.token)?;
                self.handles.insert(id.to_string(), handle);
                Ok(Some(json!({ "declared": true })))
            }
            "hydrate" => {
                let declared: Vec<Rc<StateDefinition>> = step["definitions"]
                    .as_array()
                    .expect("definitions")
                    .iter()
                    .map(|id| Rc::clone(&definitions[id.as_str().expect("an id")]))
                    .collect();
                self.documents.hydrate(&declared, context)?;
                Ok(Some(json!({ "hydrated": true })))
            }
            "watch" => {
                let id = step["document"].as_str().expect("a document").to_string();
                let key = key_of(&step["key"]);
                self.open_watch(&id, &key, context);
                Ok(Some(json!({ "watching": true })))
            }
            "fence" => {
                self.documents.fence(&self.token);
                Ok(Some(json!({ "sealed": self.token.sealed() })))
            }
            "end" => {
                self.documents.end();
                Ok(Some(json!({ "ended": true })))
            }
            other => panic!("unknown step kind {other}"),
        }
    }
}

/// The commit's counts, when the step committed.
fn counts_of(documents: &Documents, step: &Json) -> Option<CommitCounts> {
    match step["kind"].as_str().expect("a step kind") {
        "tx" | "retire" | "retireAndDraft" => Some(documents.last_commit()),
        _ => None,
    }
}

impl Replay {
    /// One address's state after a step: present, its value and its tracker's revision.
    fn snapshot(&mut self, script: &Json, context: &Context) -> Json {
        let handles = &self.handles;
        let documents = &mut self.documents;
        let mut addresses = Vec::new();
        for entry in script["addresses"].as_array().expect("addresses") {
            let id = entry["document"].as_str().expect("a document");
            let key = key_of(&entry["key"]);
            let mut record = json!({
                "document": id,
                "key": json_key(&key),
                "present": false,
                "value": Json::Null,
                "revision": Json::Null,
            });
            let read = (|| -> Result<(), DocumentError> {
                let handle = &handles[id];
                let name = handle.name().to_string();
                match (handle, &key) {
                    (Handle::Singleton(_), None) => {
                        let slot = documents.need(&name)?;
                        record["present"] = json!(slot.has(""));
                        record["revision"] = json!(slot.revision(""));
                        let value = match slot {
                            chord::documents::Slot::Singleton(slot) => slot.value()?,
                            chord::documents::Slot::Keyed(_) => panic!("a singleton"),
                        };
                        record["value"] = json!(text(&value));
                    }
                    (Handle::Keyed(handle), Some(key)) => {
                        let stored = documents.keyed(&name, handle.version())?.resolve_key(key)?;
                        record["present"] =
                            json!(documents.slot(&name).is_some_and(|slot| slot.has(&stored)));
                        record["revision"] = json!(documents.revision(&name, &stored));
                        record["value"] = match read_keyed(documents, handle, key, context)? {
                            Some(value) => json!(text(&value)),
                            None => Json::Null,
                        };
                    }
                    _ => panic!("a keyed handle needs a key and a singleton must not have one"),
                }
                Ok(())
            })();
            if let Err(error) = read {
                record["error"] = json_error(&error);
            }
            addresses.push(record);
        }
        Json::Array(addresses)
    }
}

/// A keyed document's value through its handle.
fn read_keyed(
    documents: &mut Documents,
    handle: &KeyedHandle,
    key: &JsonValue,
    context: &Context,
) -> Result<Option<JsonValue>, DocumentError> {
    handle.get(documents, key, context)
}
