// Differential tests against golden values extracted from the original TypeScript library.
//
// Each fixture is produced by tools/gen-golden.mjs, which runs the real implementation. A failure
// here means the port disagrees with the original, not that a hand-written expectation is stale.
//
// Everything runs from a single `#[test]` in fixture order, because the port holds process-global
// state exactly as the original does: the Kitty-protocol flag decides the branch every ambiguous
// sequence takes, and the keybinding registry is one installed manager. Cargo runs the tests of a
// binary on parallel threads, so two tests touching either would interleave and read each other's
// state; the two phases below are therefore plain functions called in order from `keys_match_oracle`.

use dpi_tui::{
    Key, KeyId, KeybindingsManager, decode_kitty_printable, get_keybindings, get_select_page_index,
    is_key_release, is_key_repeat, is_kitty_protocol_active, matches_key, parse_key_string,
    set_keybindings, set_kitty_protocol_active, tui_keybindings,
};
use serde_json::Value;
use std::rc::Rc;

fn fixture(name: &str) -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
    let text = std::fs::read_to_string(format!("{path}{name}.json")).unwrap_or_else(|error| {
        panic!("read fixture {name}.json: {error}; run tools/gen-golden.mjs")
    });
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture {name}.json: {error}"))
}

fn key_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("key array")
        .iter()
        .map(|key| key.as_str().expect("key string").to_string())
        .collect()
}

/// An ordered `[id, keys]` pair list, as the fixture emits to preserve the original's insertion order.
fn binding_pairs(value: &Value) -> Vec<(String, Vec<String>)> {
    value
        .as_array()
        .expect("binding pair array")
        .iter()
        .map(|pair| {
            let pair = pair.as_array().expect("pair");
            (
                pair[0].as_str().expect("binding id").to_string(),
                key_list(&pair[1]),
            )
        })
        .collect()
}

fn parsed_keys(keys: &[KeyId]) -> Vec<String> {
    keys.iter().map(|key| key.as_str().to_string()).collect()
}

/// One builder case: the `Key` helper must build the same identifier string the original does.
fn assert_builder(name: &str, actual: &KeyId, expected: &Value) {
    let expected = expected.as_str().expect("builder value");
    assert_eq!(
        actual.as_str(),
        expected,
        "Key builder {name} produced {actual:?}, expected {expected:?}"
    );
    // Round-trip: the identifier must parse back to itself, which is what makes string config safe.
    let reparsed = KeyId::parse(expected).expect("oracle identifier parses");
    assert_eq!(reparsed.as_str(), expected, "round trip of {expected:?}");
}

/// Sequence parsing, matching and printable decoding over the shared corpus.
fn check_key_sequences() {
    let data = fixture("keys");

    // parseKey and the event-type predicates, in fixture order so the protocol flag is set per case.
    for case in data["parseCases"].as_array().expect("parseCases array") {
        let input = case["input"].as_str().expect("input");
        let kitty = case["kitty"].as_bool().expect("kitty flag");
        set_kitty_protocol_active(kitty);
        assert_eq!(
            is_kitty_protocol_active(),
            kitty,
            "protocol flag is readable"
        );

        let expected_key = match &case["key"] {
            Value::Null => None,
            value => Some(value.as_str().expect("key string")),
        };
        assert_eq!(
            parse_key_string(input).as_deref(),
            expected_key,
            "parseKey({input:?}) with kitty={kitty}"
        );

        assert_eq!(
            is_key_release(input),
            case["release"].as_bool().expect("release flag"),
            "isKeyRelease({input:?})"
        );
        assert_eq!(
            is_key_repeat(input),
            case["repeat"].as_bool().expect("repeat flag"),
            "isKeyRepeat({input:?})"
        );
    }

    // decodeKittyPrintable and decodePrintableKey are protocol-independent.
    for case in data["decodeCases"].as_array().expect("decodeCases array") {
        let input = case["input"].as_str().expect("input");
        let kitty_printable = case["kittyPrintable"].as_str();
        assert_eq!(
            decode_kitty_printable(input).as_deref(),
            kitty_printable,
            "decodeKittyPrintable({input:?})"
        );
        let printable = case["printable"].as_str();
        assert_eq!(
            dpi_tui::decode_printable_key(input).as_deref(),
            printable,
            "decodePrintableKey({input:?})"
        );
    }

    // Randomized malformed sequences, which exercise the grammar's edges.
    for case in data["fuzzCases"].as_array().expect("fuzzCases array") {
        let input = case["input"].as_str().expect("input");
        set_kitty_protocol_active(case["kitty"].as_bool().expect("kitty flag"));
        let expected_key = case["key"].as_str();
        assert_eq!(
            parse_key_string(input).as_deref(),
            expected_key,
            "fuzz parseKey({input:?})"
        );
        assert_eq!(
            decode_kitty_printable(input).as_deref(),
            case["kittyPrintable"].as_str(),
            "fuzz decodeKittyPrintable({input:?})"
        );
    }

    // `Key` builder constants and modifier builders.
    for case in data["builderCases"].as_array().expect("builderCases array") {
        let name = case["name"].as_str().expect("name");
        let expected = &case["value"];
        let actual = match name {
            "escape" => Key::escape(),
            "esc" => Key::esc(),
            "enter" => Key::enter(),
            "return" => Key::return_key(),
            "tab" => Key::tab(),
            "space" => Key::space(),
            "backspace" => Key::backspace(),
            "delete" => Key::delete(),
            "insert" => Key::insert(),
            "clear" => Key::clear(),
            "home" => Key::home(),
            "end" => Key::end(),
            "pageUp" => Key::page_up(),
            "pageDown" => Key::page_down(),
            "up" => Key::up(),
            "down" => Key::down(),
            "left" => Key::left(),
            "right" => Key::right(),
            "f1" => Key::function(1),
            "f2" => Key::function(2),
            "f3" => Key::function(3),
            "f4" => Key::function(4),
            "f5" => Key::function(5),
            "f6" => Key::function(6),
            "f7" => Key::function(7),
            "f8" => Key::function(8),
            "f9" => Key::function(9),
            "f10" => Key::function(10),
            "f11" => Key::function(11),
            "f12" => Key::function(12),
            "backtick" => Key::backtick(),
            "hyphen" => Key::hyphen(),
            "equals" => Key::equals(),
            "leftbracket" => Key::left_bracket(),
            "rightbracket" => Key::right_bracket(),
            "backslash" => Key::backslash(),
            "semicolon" => Key::semicolon(),
            "quote" => Key::quote(),
            "comma" => Key::comma(),
            "period" => Key::period(),
            "slash" => Key::slash(),
            "exclamation" => Key::exclamation(),
            "at" => Key::at(),
            "hash" => Key::hash(),
            "dollar" => Key::dollar(),
            "percent" => Key::percent(),
            "caret" => Key::caret(),
            "ampersand" => Key::ampersand(),
            "asterisk" => Key::asterisk(),
            "leftparen" => Key::left_parenthesis(),
            "rightparen" => Key::right_parenthesis(),
            "underscore" => Key::underscore(),
            "plus" => Key::plus(),
            "pipe" => Key::pipe(),
            "tilde" => Key::tilde(),
            "leftbrace" => Key::left_brace(),
            "rightbrace" => Key::right_brace(),
            "colon" => Key::colon(),
            "lessthan" => Key::less_than(),
            "greaterthan" => Key::greater_than(),
            "question" => Key::question(),
            other => panic!("unknown builder case {other}"),
        };
        assert_builder(name, &actual, expected);
    }

    for case in data["combinationCases"]
        .as_array()
        .expect("combinationCases array")
    {
        let builder = case["builder"].as_str().expect("builder");
        let key = case["key"].as_str().expect("key");
        let actual = match builder {
            "ctrl" => Key::ctrl(key),
            "shift" => Key::shift(key),
            "alt" => Key::alt(key),
            "super" => Key::super_(key),
            "ctrlShift" => Key::ctrl_shift(key),
            "shiftCtrl" => Key::shift_ctrl(key),
            "ctrlAlt" => Key::ctrl_alt(key),
            "altCtrl" => Key::alt_ctrl(key),
            "shiftAlt" => Key::shift_alt(key),
            "altShift" => Key::alt_shift(key),
            "ctrlSuper" => Key::ctrl_super(key),
            "superCtrl" => Key::super_ctrl(key),
            "shiftSuper" => Key::shift_super(key),
            "superShift" => Key::super_shift(key),
            "altSuper" => Key::alt_super(key),
            "superAlt" => Key::super_alt(key),
            "ctrlShiftAlt" => Key::ctrl_shift_alt(key),
            "ctrlShiftSuper" => Key::ctrl_shift_super(key),
            other => panic!("unknown builder {other}"),
        };
        assert_builder(&format!("{builder}({key})"), &actual, &case["value"]);
    }

    // matchesKey: the fixture stores only the matching pairs of the cross product, so the test walks
    // the whole product and checks each pair against the expected set.
    let matches = &data["matchCases"];
    let inputs: Vec<&str> = matches["inputs"]
        .as_array()
        .expect("inputs array")
        .iter()
        .map(|input| input.as_str().expect("input"))
        .collect();
    // Identifiers the original's grammar rejects (an empty string, `ctrl+ctrl+a`, ...) are kept in
    // place so the fixture's pair indices still line up; they are asserted to match nothing.
    let key_ids: Vec<Option<KeyId>> = matches["keyIds"]
        .as_array()
        .expect("keyIds array")
        .iter()
        .map(|id| KeyId::parse(id.as_str().expect("key id")))
        .collect();

    for (kitty, field) in [(false, "off"), (true, "on")] {
        set_kitty_protocol_active(kitty);
        let mut expected: Vec<Vec<bool>> = vec![vec![false; key_ids.len()]; inputs.len()];
        for pair in matches[field].as_array().expect("pair array") {
            let pair = pair.as_array().expect("pair");
            let input = pair[0].as_u64().expect("input index") as usize;
            let key_id = pair[1].as_u64().expect("key id index") as usize;
            expected[input][key_id] = true;
        }

        let mut mismatches: Vec<String> = Vec::new();
        for (input_index, input) in inputs.iter().enumerate() {
            for (key_index, key_id) in key_ids.iter().enumerate() {
                let (actual, name) = match key_id {
                    Some(key_id) => (matches_key(input, key_id), key_id.as_str().to_string()),
                    None => (false, "<rejected identifier>".to_string()),
                };
                if actual != expected[input_index][key_index] && mismatches.len() < 40 {
                    mismatches.push(format!(
                        "matchesKey({input:?}, {name:?}) with kitty={kitty} expected {} got {actual}",
                        expected[input_index][key_index],
                    ));
                }
            }
        }
        assert!(
            mismatches.is_empty(),
            "{} match mismatches with kitty={kitty}:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    }

    // The fixture ends with the protocol off, which the next test relies on.
    set_kitty_protocol_active(false);
}

/// The keybinding registry: default table, user configuration, conflicts, page index, global state.
fn check_keybindings() {
    let data = fixture("keys");

    // The default table, in the original's order.
    let defaults = tui_keybindings();
    let table = data["defaultTable"].as_array().expect("defaultTable array");
    assert_eq!(defaults.len(), table.len(), "default binding count");
    for (entry, (id, definition)) in table.iter().zip(defaults.iter()) {
        let expected_id = entry["id"].as_str().expect("id");
        assert_eq!(id, expected_id, "binding id order");
        assert_eq!(
            parsed_keys(&definition.default_keys),
            key_list(&entry["defaultKeys"]),
            "default keys of {expected_id}"
        );
        assert_eq!(
            definition.description.as_deref(),
            entry["description"].as_str(),
            "description of {expected_id}"
        );
        // Every default key must parse as the identifier the original wrote, which also proves the
        // port's literal table has no typo.
        for (key, text) in definition
            .default_keys
            .iter()
            .zip(key_list(&entry["defaultKeys"]))
        {
            assert_eq!(key.as_str(), text, "default key spelling of {expected_id}");
        }
    }

    /// Rebuild the port's representation of a fixture user configuration, an ordered pair list.
    fn user_bindings(value: &Value) -> Vec<(String, Vec<KeyId>)> {
        value
            .as_array()
            .expect("config pair array")
            .iter()
            .map(|pair| {
                let pair = pair.as_array().expect("pair");
                let id = pair[0].as_str().expect("binding id").to_string();
                let keys: Vec<String> = match &pair[1] {
                    Value::String(text) => vec![text.clone()],
                    Value::Array(items) => items
                        .iter()
                        .map(|item| item.as_str().expect("key").to_string())
                        .collect(),
                    other => panic!("unexpected binding value {other:?}"),
                };
                (
                    id,
                    keys.iter()
                        .map(|text| KeyId::parse(text).expect("config key parses"))
                        .collect(),
                )
            })
            .collect()
    }

    // A manager per configuration, compared on every observable output.
    for case in data["managerCases"].as_array().expect("managerCases array") {
        let name = case["name"].as_str().expect("name");
        let manager =
            KeybindingsManager::new(tui_keybindings(), user_bindings(&case["userBindings"]));
        let snapshot = &case["snapshot"];

        for (id, keys) in binding_pairs(&snapshot["keys"]) {
            assert_eq!(
                parsed_keys(&manager.get_keys(&id)),
                keys,
                "{name}: resolved keys of {id}"
            );
        }

        let conflicts = manager.get_conflicts();
        let expected = snapshot["conflicts"].as_array().expect("conflicts array");
        assert_eq!(conflicts.len(), expected.len(), "{name}: conflict count");
        for (conflict, entry) in conflicts.iter().zip(expected.iter()) {
            assert_eq!(
                conflict.key.as_str(),
                entry["key"].as_str().expect("conflict key"),
                "{name}: conflict key spelling"
            );
            assert_eq!(
                conflict.keybindings,
                key_list(&entry["keybindings"]),
                "{name}: conflict claimants"
            );
        }

        let resolved = manager.get_resolved_bindings();
        let expected_resolved = binding_pairs(&snapshot["resolved"]);
        assert_eq!(
            resolved.len(),
            expected_resolved.len(),
            "{name}: resolved binding count"
        );
        for ((id, keys), (expected_id, expected_keys)) in
            resolved.iter().zip(expected_resolved.iter())
        {
            assert_eq!(id, expected_id, "{name}: resolved binding order");
            assert_eq!(
                parsed_keys(keys),
                *expected_keys,
                "{name}: resolved keys of {id}"
            );
        }

        let user = manager.get_user_bindings();
        let expected_user = binding_pairs(&snapshot["userBindings"]);
        assert_eq!(
            user.len(),
            expected_user.len(),
            "{name}: user binding count"
        );
        for ((id, keys), (expected_id, expected_keys)) in user.iter().zip(expected_user.iter()) {
            assert_eq!(id, expected_id, "{name}: user binding order");
            assert_eq!(
                parsed_keys(keys),
                *expected_keys,
                "{name}: user keys of {id}"
            );
        }

        // `getDefinition` must return the definition the manager was built from.
        for (id, definition) in tui_keybindings() {
            let found = manager.get_definition(&id).expect("known definition");
            assert_eq!(found, &definition, "{name}: definition of {id}");
        }
        assert!(
            manager.get_definition("tui.unknown").is_none(),
            "{name}: unknown definition is none"
        );
    }

    // A live manager's rebind sequence, replayed in order.
    let mut manager = KeybindingsManager::with_definitions(tui_keybindings());
    for event in data["managerEvents"]
        .as_array()
        .expect("managerEvents array")
    {
        let op = event["op"].as_str().expect("op");
        let result = &event["result"];
        match op {
            "getKeys" => {
                let id = event["args"][0].as_str().expect("binding id");
                assert_eq!(
                    parsed_keys(&manager.get_keys(id)),
                    key_list(result),
                    "rebind sequence: getKeys({id})"
                );
            }
            "getConflicts" => {
                let conflicts = manager.get_conflicts();
                let expected = result.as_array().expect("conflicts array");
                assert_eq!(
                    conflicts.len(),
                    expected.len(),
                    "rebind sequence: conflicts"
                );
                for (conflict, entry) in conflicts.iter().zip(expected.iter()) {
                    assert_eq!(conflict.key.as_str(), entry["key"].as_str().expect("key"));
                    assert_eq!(conflict.keybindings, key_list(&entry["keybindings"]));
                }
            }
            "getUserBindings" => {
                let user = manager.get_user_bindings();
                let expected = binding_pairs(result);
                assert_eq!(user.len(), expected.len(), "rebind sequence: user bindings");
                for ((id, keys), (expected_id, expected_keys)) in user.iter().zip(expected.iter()) {
                    assert_eq!(id, expected_id);
                    assert_eq!(parsed_keys(keys), *expected_keys);
                }
            }
            "getResolvedBindings" => {
                let resolved = manager.get_resolved_bindings();
                let expected = binding_pairs(result);
                assert_eq!(
                    resolved.len(),
                    expected.len(),
                    "rebind sequence: resolved count"
                );
                for ((id, keys), (expected_id, expected_keys)) in
                    resolved.iter().zip(expected.iter())
                {
                    assert_eq!(id, expected_id);
                    assert_eq!(parsed_keys(keys), *expected_keys);
                }
            }
            "setUserBindings" => {
                manager.set_user_bindings(user_bindings(&event["args"]));
            }
            other => panic!("unknown manager event {other}"),
        }
    }

    // getSelectPageIndex over the recorded grid.
    let page_manager = KeybindingsManager::with_definitions(tui_keybindings());
    for case in data["pageIndexCases"]
        .as_array()
        .expect("pageIndexCases array")
    {
        let data = case["data"].as_str().expect("data");
        let selected_index = case["selectedIndex"].as_u64().expect("selected") as usize;
        let item_count = case["itemCount"].as_u64().expect("count") as usize;
        let page_size = case["pageSize"].as_u64().expect("page size") as usize;
        let expected = match &case["index"] {
            Value::Null => None,
            value => Some(value.as_u64().expect("index") as usize),
        };
        assert_eq!(
            get_select_page_index(&page_manager, data, selected_index, item_count, page_size),
            expected,
            "getSelectPageIndex({data:?}, {selected_index}, {item_count}, {page_size})"
        );
    }

    // `matches` through a manager, including an unknown binding id.
    let match_manager = KeybindingsManager::new(
        tui_keybindings(),
        user_bindings(&data["managerMatchConfig"]),
    );
    for case in data["managerMatchCases"]
        .as_array()
        .expect("managerMatchCases array")
    {
        let keybinding = case["keybinding"].as_str().expect("keybinding");
        let input = case["input"].as_str().expect("input");
        assert_eq!(
            match_manager.matches(input, keybinding),
            case["matches"].as_bool().expect("matches flag"),
            "manager.matches({input:?}, {keybinding})"
        );
    }

    // The global registry, replayed as an ordered script.
    set_kitty_protocol_active(false);
    for event in data["registryEvents"]
        .as_array()
        .expect("registryEvents array")
    {
        let op = event["op"].as_str().expect("op");
        let result = &event["result"];
        match op {
            "getKeys" => {
                let id = event["args"][0].as_str().expect("binding id");
                assert_eq!(
                    parsed_keys(&get_keybindings().get_keys(id)),
                    key_list(result),
                    "registry: getBindings().getKeys({id})"
                );
            }
            "identity" => {
                // The original returns the same manager object on every call; the port returns a
                // shared `Rc`, so identity between two calls is the same guarantee.
                let first = get_keybindings();
                let second = get_keybindings();
                assert_eq!(
                    Rc::ptr_eq(&first, &second),
                    result.as_bool().expect("flag"),
                    "registry: identity"
                );
            }
            "setKeybindings" => {
                let config = user_bindings(&event["args"]);
                set_keybindings(Rc::new(KeybindingsManager::new(tui_keybindings(), config)));
            }
            other => panic!("unknown registry event {other}"),
        }
    }

    // The fixture's first registry event proves the default manager is built on demand.
    set_keybindings(Rc::new(KeybindingsManager::with_definitions(
        tui_keybindings(),
    )));
    set_kitty_protocol_active(false);
}

/// Every recorded case, in the order the fixture produced them.
#[test]
fn keys_match_oracle() {
    check_key_sequences();
    check_keybindings();
}
