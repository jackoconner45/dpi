// The oracle: `core/keybindings.ts` against the original's answers.
//
// Every expectation in `tests/fixtures/coding_agent_keybindings.json` was recorded by
// `tools/suites/coding_agent_keybindings.mjs` from the real TypeScript. `KEYBINDINGS` and
// `APP_KEYBINDINGS` are module constants baked from `process.platform` and `useWindowsKeybindings()`,
// so the suite imported the module once per host with that host's platform and WSL variables set;
// this test passes the same host as [`NodePlatform`] and an [`EnvValues`] pair list.
//
// What makes the comparison fair rather than convenient:
//
//   * The whole resolved table is compared per host - id, keys and description, in table order - so a
//     default that differs by one key, or an entry in the wrong place, fails.
//   * The key-id corpus is the real `KeyIdSchema`'s verdict on every base key, every modifier
//     combination, the repeated-modifier forms, the case variants and the empty and whitespace
//     forms; the port's rule is compared to it instead of to a reading of the pattern.
//   * The migration cases cover every legacy name at once, a legacy name that collides with its
//     current spelling, unknown extras (which are sorted) and non-string values.
//   * The file cases write the recorded text to a real temporary directory and go through
//     `KeybindingsManager::create`, so `loadRawConfig`'s BOM strip, its rejection of a non-object and
//     its handling of an array are exercised rather than bypassed. `reload` re-reads the same file.
//
// The one shape difference is stated in the module doc: the original writes a single key as a bare
// string in `getResolvedBindings`/`getUserBindings`, while the port's `KeybindingsConfig` always
// holds a list. The helpers below normalize the recorded value to a list, which is the same
// normalization every consumer in the package does.

use dpi_ai_core::JsonValue;
use dpi_coding_agent::core::keybindings::{
    KeybindingsManager, NodePlatform, is_valid_key_id, keybinding_ids, keybinding_value_is_valid,
    keybindings, migrate_keybindings_config, order_keybindings_config, to_keybindings_config,
    use_windows_keybindings,
};
use dpi_coding_agent::resolve_config_value::EnvValues;
use dpi_tui::keybindings::KeybindingsConfig;
use serde_json::Value;

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_keybindings.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_keybindings to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

fn environment(value: &Value) -> EnvValues {
    value
        .as_object()
        .expect("an object")
        .iter()
        .map(|(name, entry)| (name.clone(), entry.as_str().expect("a string").to_owned()))
        .collect()
}

/// A recorded config value as the list of keys the port holds: a bare string is one key.
fn keys_of(value: &Value) -> Vec<String> {
    match value {
        Value::String(text) => vec![text.clone()],
        Value::Array(items) => items
            .iter()
            .map(|item| item.as_str().expect("a key").to_owned())
            .collect(),
        other => panic!("unexpected binding value {other}"),
    }
}

fn as_pairs(config: &KeybindingsConfig) -> Vec<(String, Vec<String>)> {
    config
        .iter()
        .map(|(name, keys)| {
            (
                name.clone(),
                keys.iter().map(|key| key.as_str().to_owned()).collect(),
            )
        })
        .collect()
}

fn scratch_dir(name: &str) -> std::path::PathBuf {
    let safe: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("coding-agent-keybindings")
        .join(safe);
    std::fs::create_dir_all(&dir).expect("the target tmpdir is writable");
    dir
}

#[test]
fn every_key_id_the_schema_accepts_is_accepted() {
    let data = fixture();
    for case in data["keyId"]["cases"].as_array().expect("cases") {
        let text = case["value"].as_str().expect("value");
        assert_eq!(
            is_valid_key_id(text),
            case["valid"].as_bool().expect("valid"),
            "KeyIdSchema's verdict on {text:?}"
        );
    }
    let base = data["keyId"]["baseKeys"].as_array().expect("baseKeys");
    assert_eq!(base.len(), 61, "every base key is recorded");
    for key in base {
        let text = key.as_str().expect("a base key");
        assert!(is_valid_key_id(text), "{text:?} is a base key");
        assert!(
            is_valid_key_id(&format!("ctrl+{text}")),
            "ctrl+{text:?} is valid"
        );
    }
}

#[test]
fn every_binding_value_the_schema_accepts_is_accepted() {
    let data = fixture();
    for case in data["keyId"]["values"].as_array().expect("cases") {
        let value = JsonValue::from(case["value"].clone());
        assert_eq!(
            keybinding_value_is_valid(&value),
            case["valid"].as_bool().expect("valid"),
            "KeybindingValueSchema's verdict on {}",
            case["name"].as_str().expect("name")
        );
    }
}

#[test]
fn the_table_matches_the_original_for_each_host() {
    let data = fixture();
    for host in data["hosts"].as_array().expect("hosts") {
        let name = host["name"].as_str().expect("name");
        let platform = NodePlatform::from_name(host["platform"].as_str().expect("platform"));
        let env = environment(&host["env"]);
        assert_eq!(
            use_windows_keybindings(platform, &env),
            host["windowsKeybindings"]
                .as_bool()
                .expect("windowsKeybindings"),
            "{name}: useWindowsKeybindings"
        );

        let table = keybindings(platform, &env);
        let expected = host["entries"].as_array().expect("entries");
        assert_eq!(table.len(), expected.len(), "{name}: table length");
        for (index, (id, definition)) in table.iter().enumerate() {
            let case = &expected[index];
            assert_eq!(*id, case[0].as_str().expect("id"), "{name}: id at {index}");
            assert_eq!(
                definition
                    .default_keys
                    .iter()
                    .map(|key| key.as_str())
                    .collect::<Vec<_>>(),
                case[1]
                    .as_array()
                    .expect("keys")
                    .iter()
                    .map(|key| key.as_str().expect("a key"))
                    .collect::<Vec<_>>(),
                "{name}: {id} default keys"
            );
            assert_eq!(
                definition.description.as_deref(),
                case[2].as_str(),
                "{name}: {id} description"
            );
        }
    }
}

#[test]
fn the_ids_are_the_tables_order() {
    let data = fixture();
    let host = &data["hosts"][0];
    let ids: Vec<String> = host["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|entry| entry[0].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(keybinding_ids(), ids, "the id list is the table's order");
}

#[test]
fn the_migration_matches_the_original() {
    let data = fixture();
    for case in data["migrations"].as_array().expect("cases") {
        let name = case["name"].as_str().expect("name");
        let raw: Vec<(String, JsonValue)> = case["raw"]
            .as_array()
            .expect("raw")
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().expect("a name").to_owned(),
                    JsonValue::from(pair[1].clone()),
                )
            })
            .collect();
        let result = migrate_keybindings_config(&raw);
        assert_eq!(
            result.migrated,
            case["migrated"].as_bool().expect("migrated"),
            "{name}: migrated"
        );
        let expected: Vec<(String, JsonValue)> = case["config"]
            .as_array()
            .expect("config")
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().expect("a name").to_owned(),
                    JsonValue::from(pair[1].clone()),
                )
            })
            .collect();
        assert_eq!(result.config, expected, "{name}: config after migration");
    }
}

#[test]
fn a_config_file_resolves_like_the_original() {
    let data = fixture();
    let env = EnvValues::new();
    for case in data["files"].as_array().expect("files") {
        let name = case["name"].as_str().expect("name");
        let dir = scratch_dir(name);
        let path = dir.join("keybindings.json");
        match case["text"].as_str() {
            Some(text) => std::fs::write(&path, text).expect("the scratch directory is writable"),
            None => {
                if path.exists() {
                    std::fs::remove_file(&path).expect("the scratch file is removable");
                }
            }
        }

        let mut manager = KeybindingsManager::create(
            NodePlatform::Linux,
            &env,
            dir.to_str().expect("the scratch path is UTF-8"),
        );
        let expected_user: Vec<(String, Vec<String>)> = case["user"]
            .as_array()
            .expect("user")
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().expect("a name").to_owned(),
                    keys_of(&pair[1]),
                )
            })
            .collect();
        assert_eq!(
            as_pairs(&manager.get_user_bindings()),
            expected_user,
            "{name}: the loaded user bindings"
        );

        manager.reload();
        let expected_reloaded: Vec<(String, Vec<String>)> = case["reloaded"]
            .as_array()
            .expect("reloaded")
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().expect("a name").to_owned(),
                    keys_of(&pair[1]),
                )
            })
            .collect();
        assert_eq!(
            as_pairs(&manager.get_user_bindings()),
            expected_reloaded,
            "{name}: the user bindings after reload"
        );

        let effective = manager.get_effective_config();
        let recorded = case["effective"].as_object().expect("effective");
        assert_eq!(
            effective.len(),
            recorded.len(),
            "{name}: the resolved config covers every binding"
        );
        for (id, keys) in &effective {
            let expected = recorded
                .get(id)
                .unwrap_or_else(|| panic!("{name}: {id} is not in the recorded config"));
            assert_eq!(
                keys.iter().map(|key| key.as_str()).collect::<Vec<_>>(),
                keys_of(expected),
                "{name}: {id} resolved keys"
            );
        }

        let conflicts: Vec<(String, Vec<String>)> = manager
            .get_conflicts()
            .iter()
            .map(|conflict| {
                (
                    conflict.key.as_str().to_owned(),
                    conflict.keybindings.clone(),
                )
            })
            .collect();
        let expected_conflicts: Vec<(String, Vec<String>)> = case["conflicts"]
            .as_array()
            .expect("conflicts")
            .iter()
            .map(|conflict| {
                (
                    conflict[0].as_str().expect("a key").to_owned(),
                    conflict[1]
                        .as_array()
                        .expect("bindings")
                        .iter()
                        .map(|binding| binding.as_str().expect("a binding").to_owned())
                        .collect(),
                )
            })
            .collect();
        assert_eq!(conflicts, expected_conflicts, "{name}: conflicts");
    }
}

#[test]
fn an_order_that_names_only_extras_sorts_them() {
    let config: Vec<(String, JsonValue)> = vec![
        ("zzz".to_owned(), JsonValue::from("alt+z")),
        ("aaa".to_owned(), JsonValue::from("alt+a")),
        ("app.clear".to_owned(), JsonValue::from("ctrl+k")),
    ];
    let ordered = order_keybindings_config(config);
    assert_eq!(
        ordered
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        vec!["app.clear", "aaa", "zzz"],
        "known ids in table order, then extras sorted"
    );
    let parsed = to_keybindings_config(&ordered);
    assert_eq!(
        parsed.len(),
        3,
        "every schema-valid value survives the conversion"
    );
}
