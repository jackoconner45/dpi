// Differential tests for Chord's foundation against the original TypeScript package.
//
// The fixture is produced by `tools/suites/chord_foundation.mjs`, which imports the real modules and
// records what they did: contract fingerprints, `hash64`, error envelopes, params and address keys,
// canonical JSON, principal keys and the error table. This file rebuilds the same declarations through the
// port and compares the results field by field, so a disagreement names the case rather than only "differs".
//
// Regenerate: `node --conditions=source tools/gen-golden.mjs chord_foundation > crates/chord/tests/fixtures/chord_foundation.json`
// (run from `packages/chord`, whose `node_modules` resolves `@earendil-works/pi-schema`).

use std::rc::Rc;

use chord::context::background_context;
use chord::contracts::{
    Bounds, ContractKind, HostKind, LocalDeclaration, LocalMember, RemoteDeclaration, Schema,
    StateDeclaration, arr, event, evolve, grantable, int, keyed, lit_value, local, method, obj,
    one_of, opt, queries, remote, str, union,
};
use chord::data::{
    ChordError, InvalidReason, Principal, canonical_json, canonical_json_only, check_params,
    identity_key, join_key, principal_json, principal_key,
};
use chord::json::JsonValue;
use dpi_schema::Value;
use serde_json::Value as Json;

fn fixture() -> Json {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/chord_foundation.json"
    );
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// The fixture's JSON as Chord's value type, which the ports read.
fn value(json: &Json) -> JsonValue {
    let text = serde_json::to_string(json).expect("the fixture is JSON");
    dpi_schema::json::parse(&text).expect("the fixture parses")
}

/// A host kind the fixture's contracts place their objects on.
fn server() -> HostKind {
    HostKind::declare("server", Vec::new()).expect("server is a valid kind")
}

/// A host kind with an `id` string, as the fixture's addresses use.
fn session() -> HostKind {
    HostKind::declare("session", vec![("id".to_string(), str())]).expect("session is a valid kind")
}

fn host_address() -> chord::contracts::HostAddress {
    let server = server();
    Rc::new(move |_params| server.address(&JsonValue::object(Vec::<(Rc<str>, JsonValue)>::new())))
}

fn state(schema: Schema) -> StateDeclaration {
    StateDeclaration::Plain(schema)
}

#[test]
fn pins_the_normal_form_version_and_the_protocol_version() {
    let fixture = fixture();
    assert_eq!(
        fixture["normalFormVersion"].as_u64().unwrap() as u32,
        chord::contracts::NORMAL_FORM_VERSION
    );
    assert_eq!(
        fixture["protocolVersion"].as_u64().unwrap() as u32,
        chord::data::PROTOCOL_VERSION
    );
}

#[test]
fn pins_the_error_table() {
    let fixture = fixture();
    let mut pinned = Vec::new();
    for entry in fixture["errorTable"].as_array().expect("a list") {
        let code = entry["code"].as_str().expect("a code");
        let reasons: Vec<String> = entry["reasons"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|reason| reason.as_str().expect("a reason").to_string())
            .collect();
        pinned.push((code.to_string(), reasons));
    }
    // Every code and reason of the original's table, with the order it declares them in. A change here is a
    // link protocol change.
    assert_eq!(
        pinned,
        vec![
            (
                "invalid".to_string(),
                vec![
                    "args",
                    "params",
                    "member",
                    "host_address",
                    "reentrant",
                    "read_after_bulk",
                    "cycle"
                ]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
            ),
            (
                "contract_mismatch".to_string(),
                vec!["updating".to_string()]
            ),
            ("forbidden".to_string(), vec!["revoked".to_string()]),
            ("gone".to_string(), Vec::new()),
            ("not_ready".to_string(), Vec::new()),
            (
                "released".to_string(),
                vec!["ended", "closed", "settled", "version", "discarded"]
                    .into_iter()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            ),
            ("too_large".to_string(), vec!["part".to_string()]),
            (
                "unavailable".to_string(),
                vec![
                    "locked",
                    "park_timeout",
                    "busy",
                    "storage_failed",
                    "undeclared",
                    "version",
                    "reload_cycle"
                ]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
            ),
            ("aborted".to_string(), Vec::new()),
        ]
    );
}

#[test]
fn hash64_matches_the_original() {
    let fixture = fixture();
    for entry in fixture["hashes"].as_array().expect("a list") {
        let text = entry["text"].as_str().expect("a text");
        let hash = entry["hash"].as_str().expect("a hash");
        assert_eq!(chord::contracts::hash64(text), hash, "hash64({text:?})");
    }
}

#[test]
fn a_contracts_fingerprint_matches_the_original() {
    let fixture = fixture();
    let notes = remote(
        "notes",
        RemoteDeclaration {
            version: 1,
            params: vec![("session".to_string(), str())],
            host_address: host_address(),
            admission: None,
            state: vec![("notes".to_string(), state(obj([("text", str())])))],
            methods: vec![(
                "add".to_string(),
                chord::contracts::MethodDeclaration::Grantable(method_with_args_and_result(
                    obj([("text", str())]),
                    str(),
                )),
            )],
            events: Vec::new(),
            flags: vec![(
                "export".to_string(),
                chord::contracts::MessageData::new("notes", "export", Vec::new()),
            )],
        },
    )
    .expect("notes declares");
    assert_eq!(
        notes.fingerprint(),
        fixture["contracts"]["notes"]["fingerprint"]
            .as_str()
            .unwrap()
    );
    assert_eq!(notes.name(), "notes");
    assert_eq!(notes.kind(), ContractKind::Remote);
    assert_eq!(notes.version(), 1);

    let bare = remote(
        "bare",
        RemoteDeclaration {
            version: 1,
            params: Vec::new(),
            host_address: host_address(),
            admission: None,
            state: Vec::new(),
            methods: Vec::new(),
            events: Vec::new(),
            flags: Vec::new(),
        },
    )
    .expect("bare declares");
    assert_eq!(
        bare.fingerprint(),
        fixture["contracts"]["bare"]["fingerprint"]
            .as_str()
            .unwrap()
    );
}

/// `method(args, result)`, named so a declaration reads like the original's.
fn method_with_args_and_result(args: Schema, result: Schema) -> chord::contracts::Method {
    chord::contracts::method_with(args, result)
}

#[test]
fn a_local_contract_with_every_member_kind_fingerprints_alike() {
    let fixture = fixture();
    let store = local(
        "store",
        LocalDeclaration {
            version: 3,
            params: vec![("session".to_string(), str())],
            members: vec![
                ("count".to_string(), LocalMember::State(int())),
                ("note".to_string(), LocalMember::Keyed(keyed(str()))),
                (
                    "meta".to_string(),
                    LocalMember::Keyed(chord::contracts::keyed_by(obj([("at", str())]), session())),
                ),
                ("clear".to_string(), LocalMember::Method(method())),
                (
                    "paddle".to_string(),
                    LocalMember::Event(event(obj([("x", int()), ("y", int())]))),
                ),
                (
                    "sessions".to_string(),
                    LocalMember::Queries(queries(
                        obj([("id", str())]),
                        vec![("visible".to_string(), obj([("archived", opt(int()))]))],
                    )),
                ),
                ("note2".to_string(), LocalMember::Keyed(keyed(str()))),
            ],
        },
    )
    .expect("store declares");
    assert_eq!(
        store.fingerprint(),
        fixture["contracts"]["store"]["fingerprint"]
            .as_str()
            .unwrap()
    );
}

#[test]
fn every_version_of_an_evolved_history_fingerprints_alike() {
    let fixture = fixture();
    let v1 = local(
        "evolved",
        LocalDeclaration {
            version: 1,
            params: Vec::new(),
            members: vec![
                ("s".to_string(), LocalMember::State(str())),
                ("m".to_string(), LocalMember::Method(method())),
                ("gone".to_string(), LocalMember::State(str())),
            ],
        },
    )
    .expect("v1 declares");
    let v2 = evolve(&v1, |editor| {
        editor.state("s", &int())?;
        editor.remove_method("m")
    })
    .expect("v2 edits");
    let v3 = evolve(&v2, |editor| {
        editor.add_state(
            "t",
            chord::contracts::StateAdded::plain(arr(str(), Bounds::new())),
        )?;
        editor.add_event("e", chord::contracts::StateAdded::plain(int()))
    })
    .expect("v3 edits");
    assert_eq!(
        v1.fingerprint(),
        fixture["contracts"]["evolved"]["v1"]["fingerprint"]
            .as_str()
            .unwrap()
    );
    assert_eq!(
        v2.fingerprint(),
        fixture["contracts"]["evolved"]["v2"]["fingerprint"]
            .as_str()
            .unwrap()
    );
    assert_eq!(
        v3.fingerprint(),
        fixture["contracts"]["evolved"]["v3"]["fingerprint"]
            .as_str()
            .unwrap()
    );
    assert_eq!((v1.version(), v2.version(), v3.version()), (1, 2, 3));
}

#[test]
fn a_schemas_fingerprint_matches_the_original_case_by_case() {
    let fixture = fixture();
    let declared = |schema: Schema| {
        remote(
            "n",
            RemoteDeclaration {
                version: 1,
                params: Vec::new(),
                host_address: host_address(),
                admission: None,
                state: vec![("s".to_string(), state(schema))],
                methods: Vec::new(),
                events: Vec::new(),
                flags: Vec::new(),
            },
        )
        .expect("n declares")
        .fingerprint()
        .to_string()
    };
    let from_value = |json: &Json| Schema::from_value(value(json));
    let cases = fixture["contracts"]["schemas"].as_object().expect("a map");
    for (case, expected) in cases {
        let expected = expected.as_str().expect("a fingerprint");
        let schema = match case.as_str() {
            "plain" => str(),
            "annotated" => from_value(&serde_json::json!({
                "type": "string", "title": "T", "description": "d", "examples": ["x"]
            })),
            "withDefault" => from_value(&serde_json::json!({ "type": "string", "default": "x" })),
            "withBounds" => from_value(&serde_json::json!({ "type": "string", "maxLength": 3 })),
            "withFormat" => from_value(&serde_json::json!({ "type": "string", "format": "email" })),
            "unionOne" => union(vec![str(), int()]),
            "unionOther" => union(vec![int(), str()]),
            "closedObj" => obj(Vec::<(String, Schema)>::new()),
            "openObj" => from_value(&serde_json::json!({ "type": "object", "properties": {} })),
            "readOnly" => from_value(&serde_json::json!({ "type": "string", "readOnly": true })),
            "withBytes" => chord::contracts::bytes(Bounds::new().max(4.0)),
            "nullable" => union(vec![str(), chord::contracts::nul()]),
            "sortedRequired" => from_value(&serde_json::json!({
                "type": "object",
                "properties": { "b": { "type": "string" }, "a": { "type": "string" } },
                "required": ["b", "a"]
            })),
            "sortedRequiredOther" => from_value(&serde_json::json!({
                "type": "object",
                "properties": { "a": { "type": "string" }, "b": { "type": "string" } },
                "required": ["a", "b"]
            })),
            "oneOfLiterals" => one_of(["read", "write"]),
            "oneOfOtherOrder" => one_of(["write", "read"]),
            other => panic!("the fixture has a case this test does not build: {other}"),
        };
        assert_eq!(declared(schema), expected, "schema case {case}");
    }
}

#[test]
fn params_order_and_the_name_are_what_the_fingerprint_does_and_does_not_cover() {
    let fixture = fixture();
    let ab = remote(
        "n",
        RemoteDeclaration {
            version: 1,
            params: vec![("a".to_string(), str()), ("b".to_string(), int())],
            host_address: host_address(),
            admission: None,
            state: Vec::new(),
            methods: Vec::new(),
            events: Vec::new(),
            flags: Vec::new(),
        },
    )
    .expect("ab declares");
    let ba = remote(
        "n",
        RemoteDeclaration {
            version: 1,
            params: vec![("b".to_string(), int()), ("a".to_string(), str())],
            host_address: host_address(),
            admission: None,
            state: Vec::new(),
            methods: Vec::new(),
            events: Vec::new(),
            flags: Vec::new(),
        },
    )
    .expect("ba declares");
    assert_eq!(
        ab.fingerprint(),
        fixture["contracts"]["paramOrder"]["ab"]["fingerprint"]
            .as_str()
            .unwrap()
    );
    assert_eq!(
        ba.fingerprint(),
        fixture["contracts"]["paramOrder"]["ba"]["fingerprint"]
            .as_str()
            .unwrap()
    );
    assert_ne!(ab.fingerprint(), ba.fingerprint());

    // The name and the version are not in the fingerprint.
    assert_eq!(
        fixture["contracts"]["nameAndVersion"]["a1"]["fingerprint"],
        fixture["contracts"]["nameAndVersion"]["b7"]["fingerprint"]
    );
}

#[test]
fn an_error_envelope_round_trips_as_the_original_writes_it() {
    let fixture = fixture();
    for entry in fixture["errors"].as_array().expect("a list") {
        let expected = value(&entry["json"]);
        let code = entry["code"].as_str().expect("a code");
        let error = match code {
            "invalid" => ChordError::invalid(
                InvalidReason::from_wire(entry["reason"].as_str().expect("a reason"))
                    .expect("a reason"),
                entry["json"]["message"].as_str().expect("a message"),
                match entry["reason"].as_str() {
                    Some("args") if entry["json"]["message"] == "args/x: expected string" => None,
                    _ => None,
                },
            ),
            "forbidden" => match entry["reason"].as_str() {
                None => ChordError::forbidden(
                    entry["json"]["message"].as_str().expect("a message"),
                    None,
                ),
                Some(reason) => {
                    assert_eq!(reason, "revoked");
                    ChordError::new(
                        chord::data::ChordErrorKind::Forbidden(Some(
                            chord::data::ForbiddenReason::Revoked,
                        )),
                        entry["json"]["message"].as_str().expect("a message"),
                        Some(value(&entry["json"]["details"])),
                    )
                }
            },
            other => panic!("the fixture has a code this test does not build: {other}"),
        };
        // Compare the envelopes field by field: the original's `toJSON` spreads a fixed field order, which a
        // JSON object carries only if the reader preserves it, so the fields are what the port must match.
        let ours = error.to_json();
        let theirs = value(&entry["json"]);
        assert!(
            same_fields(&ours, &theirs),
            "envelope for {code}: ours {} theirs {}",
            dpi_schema::json::stringify(&ours),
            dpi_schema::json::stringify(&theirs)
        );
        // And what rebuilding it from the wire gives: the same code, reason and message.
        let rebuilt = ChordError::from_json(&expected).expect("its own envelope");
        assert_eq!(rebuilt.code(), entry["expectCode"].as_str().unwrap());
        assert_eq!(rebuilt.reason(), entry["expectReason"].as_str());
        assert_eq!(
            rebuilt.message(),
            entry["json"]["message"].as_str().unwrap()
        );
    }
}

#[test]
fn a_malformed_envelope_is_refused() {
    let fixture = fixture();
    for entry in fixture["badEnvelopes"].as_array().expect("a list") {
        let raw = value(&entry["raw"]);
        let refused = ChordError::from_json(&raw).is_err();
        assert_eq!(
            refused,
            entry["refused"].as_bool().expect("a verdict"),
            "envelope {}",
            raw_string(&raw)
        );
    }
}

/// Whether two objects have the same fields, whatever their order.
fn same_fields(left: &JsonValue, right: &JsonValue) -> bool {
    chord::data::same_json(left, right, None)
}

fn raw_string(value: &JsonValue) -> String {
    dpi_schema::json::stringify(value)
}

#[test]
fn a_checked_params_key_and_identity_match_the_original() {
    let fixture = fixture();
    let contract = remote(
        "notes",
        RemoteDeclaration {
            version: 1,
            params: vec![("session".to_string(), str()), ("shard".to_string(), int())],
            host_address: host_address(),
            admission: None,
            state: Vec::new(),
            methods: Vec::new(),
            events: Vec::new(),
            flags: Vec::new(),
        },
    )
    .expect("notes declares");
    let data = contract.data();
    let context = background_context();
    for entry in fixture["params"].as_array().expect("a list") {
        let input = value(&entry["input"]);
        let expect_ok = entry["expectOk"].as_bool().expect("a verdict");
        let checked = check_params(data, &input, &context);
        match (expect_ok, checked) {
            (true, Ok((_, key))) => {
                assert_eq!(
                    key,
                    entry["key"].as_str().unwrap(),
                    "key of {}",
                    raw_string(&input)
                );
                assert_eq!(
                    identity_key(data, &key, Some("guest|S1")),
                    entry["identity"].as_str().unwrap(),
                    "identity of {}",
                    raw_string(&input)
                );
                assert_eq!(
                    identity_key(data, &key, None),
                    entry["localIdentity"].as_str().unwrap()
                );
            }
            (false, Err(error)) => {
                assert_eq!(error.code(), entry["code"].as_str().unwrap());
                assert_eq!(error.reason(), entry["reason"].as_str());
                assert_eq!(error.message(), entry["message"].as_str().unwrap());
            }
            (true, Err(error)) => panic!("{} was refused: {}", raw_string(&input), error),
            (false, Ok(_)) => panic!("{} was accepted", raw_string(&input)),
        }
    }
}

#[test]
fn an_address_key_matches_the_original() {
    let fixture = fixture();
    let session = session();
    let server = server();
    for entry in fixture["addresses"].as_array().expect("a list") {
        let kind = entry["kind"].as_str().expect("a kind");
        let input = value(&entry["input"]);
        let declared = match kind {
            "session" => &session,
            "server" => &server,
            other => panic!("the fixture has a kind this test does not build: {other}"),
        };
        let address = declared.address(&input);
        assert_eq!(address.key, entry["key"].as_str().unwrap(), "key of {kind}");
        // A key turns back into an address with the same key, which is what a stored key needs.
        let restored = declared.address_of_key(&address.key).expect("its own key");
        assert_eq!(restored.key, address.key);
    }
}

#[test]
fn canonical_json_matches_the_original() {
    let fixture = fixture();
    let context = background_context();
    for entry in fixture["canonical"].as_array().expect("a list") {
        let input = value(&entry["input"]);
        assert_eq!(
            canonical_json(&input, &context),
            entry["text"].as_str().unwrap(),
            "canonical text of {}",
            raw_string(&input)
        );
    }
}

#[test]
fn a_canonical_only_refusal_is_the_originals() {
    let fixture = fixture();
    let refusal = &fixture["canonicalRefusal"];
    assert!(refusal["refused"].as_bool().unwrap());
    let context = background_context();
    let error = canonical_json_only(&JsonValue::object([("a", JsonValue::Undefined)]), &context)
        .expect_err("a value with undefined is no JSON");
    assert_eq!(error.code(), refusal["code"].as_str().unwrap());
    assert_eq!(error.reason(), refusal["reason"].as_str());
    assert_eq!(error.message(), refusal["message"].as_str().unwrap());
}

#[test]
fn a_principal_key_and_wire_text_match_the_original() {
    let fixture = fixture();
    let context = background_context();
    for entry in fixture["principals"].as_array().expect("a list") {
        // The field order as pairs: a JSON object read back from a fixture file keeps its order only when
        // the reader preserves it, and the wire text decides on it.
        let fields: Vec<(Rc<str>, JsonValue)> = entry["pairs"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|pair| {
                let pair = pair.as_array().expect("a pair");
                (
                    Rc::from(pair[0].as_str().expect("a field name")),
                    value(&pair[1]),
                )
            })
            .collect();
        let input = JsonValue::object(fields);
        let principal = Principal::from_json(&input).expect("a principal");
        assert_eq!(
            principal_key(&principal, &context, None),
            entry["key"].as_str().unwrap()
        );
        assert_eq!(
            &*principal_json(&principal, &context),
            entry["wire"].as_str().unwrap()
        );
    }
}

#[test]
fn join_keys_escape_as_the_original_escapes_them() {
    let fixture = fixture();
    for entry in fixture["joinKeys"].as_array().expect("a list") {
        let parts: Vec<String> = entry["parts"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|part| part.as_str().expect("a part").to_string())
            .collect();
        assert_eq!(
            join_key(&parts),
            entry["key"].as_str().unwrap(),
            "parts {parts:?}"
        );
    }
}

#[test]
fn a_declaration_this_port_cannot_build_is_not_in_the_fixture() {
    // A guard for the schema cases: every case name the fixture has is one `the_schema_cases` builds.
    // A fixture regenerated with a new case fails here rather than being silently skipped.
    let fixture = fixture();
    let cases = fixture["contracts"]["schemas"].as_object().expect("a map");
    let known = [
        "plain",
        "annotated",
        "withDefault",
        "withBounds",
        "withFormat",
        "unionOne",
        "unionOther",
        "closedObj",
        "openObj",
        "readOnly",
        "withBytes",
        "nullable",
        "sortedRequired",
        "sortedRequiredOther",
        "oneOfLiterals",
        "oneOfOtherOrder",
    ];
    for case in cases.keys() {
        assert!(
            known.contains(&case.as_str()),
            "the fixture has a schema case the test does not build: {case}"
        );
    }
    let _ = (grantable::<Schema>, lit_value(Value::Null));
}
