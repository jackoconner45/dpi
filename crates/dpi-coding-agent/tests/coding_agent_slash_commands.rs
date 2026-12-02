// The oracle: `core/slash-commands.ts` against the original's table.
//
// The fixture's `slashCommands` member was recorded by `tools/suites/coding_agent_prompt.mjs` from
// the real `BUILTIN_SLASH_COMMANDS`, with `APP_NAME` whatever the checkout resolves to. The table's
// order is part of the contract, so the comparison walks it position by position.
//
// The one member the original interpolates at module load is `/quit`'s description. The fixture pins
// it for this checkout's app name; the unit test below covers the substitution for another name,
// which no single recorded table can.

use dpi_coding_agent::core::slash_commands::{SlashCommandSource, builtin_slash_commands};
use serde_json::Value;

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_prompt.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_prompt to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

#[test]
fn the_builtin_table_matches_the_original() {
    let data = fixture();
    let app_name = data["slashCommands"]["appName"].as_str().expect("appName");
    let expected = data["slashCommands"]["commands"]
        .as_array()
        .expect("commands");
    let commands = builtin_slash_commands(app_name);

    assert_eq!(commands.len(), expected.len(), "the table's length");
    for (command, case) in commands.iter().zip(expected) {
        assert_eq!(
            command.name,
            case["name"].as_str().expect("name"),
            "a command's name"
        );
        assert_eq!(
            command.description,
            case["description"].as_str().expect("description"),
            "{}'s description",
            command.name
        );
        assert_eq!(
            command.argument_hint.as_deref(),
            case["argumentHint"].as_str(),
            "{}'s argument hint",
            command.name
        );
    }
}

#[test]
fn quit_names_the_app_it_was_built_for() {
    let commands = builtin_slash_commands("tau");
    let quit = commands.last().expect("the table is not empty");
    assert_eq!(quit.name, "quit");
    assert_eq!(quit.description, "Quit tau");
}

#[test]
fn a_loaded_command_names_its_source() {
    assert_eq!(SlashCommandSource::Extension.as_str(), "extension");
    assert_eq!(SlashCommandSource::Prompt.as_str(), "prompt");
    assert_eq!(SlashCommandSource::Skill.as_str(), "skill");
}
