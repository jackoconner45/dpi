// The oracle: `core/system-prompt.ts` against the original's answers.
//
// The prompt is a long string a model reads, so every case in
// `tests/fixtures/coding_agent_prompt.json` records it whole; nothing here is a hand-written
// expectation. `tools/suites/coding_agent_prompt.mjs` recorded the cases by importing the real
// TypeScript and calling it with the same options.
//
// What makes the comparison fair rather than convenient:
//
//   * The rendered prompt and the ordered section list are compared separately. The prompt is what
//     the model sees; the sections are what a mid-conversation update patches, so a port that
//     rendered the same text with the sections in another order would still be wrong.
//   * The cases cover the branches that decide the shape: no tools, hidden tools, an empty snippet,
//     the bash/PowerShell rules, a custom prompt, a custom section that overrides a default one, and
//     every skills case (a reader, only bash, a hidden reader, no reader, all hidden).
//   * A forced prompt is compared as content with no sections, because the transcript replays it that
//     way and an empty forced prompt is still a forced prompt.
//   * The docs section embeds three paths from the package directory, so the fixture records them and
//     the test passes the recorded package directory, which is what the original's `getPackageDir()`
//     answered.

use dpi_ai_core::OrderedMap;
use dpi_coding_agent::core::agent_session::seams::ContextFile;
use dpi_coding_agent::core::system_prompt::{
    BuildSystemPromptOptions, NormalizedBuildSystemPromptOptions, PromptSkill,
    SystemPromptSections, build_system_prompt, build_system_prompt_sections,
    build_system_prompt_state, diff_system_prompt_sections, format_skills_for_prompt,
    normalize_build_system_prompt_options,
};
use serde_json::Value;

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_prompt.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_prompt to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("an array")
        .iter()
        .map(|entry| entry.as_str().expect("a string").to_owned())
        .collect()
}

fn pairs(value: &Value) -> Vec<(String, String)> {
    value
        .as_array()
        .expect("pairs")
        .iter()
        .map(|pair| {
            (
                pair[0].as_str().expect("a name").to_owned(),
                pair[1].as_str().expect("a value").to_owned(),
            )
        })
        .collect()
}

fn ordered(value: &Value) -> OrderedMap<String> {
    let mut map = OrderedMap::new();
    for (name, entry) in pairs(value) {
        map.insert(name, entry);
    }
    map
}

fn ordered_lists(value: &Value) -> OrderedMap<Vec<String>> {
    let mut map = OrderedMap::new();
    for pair in value.as_array().expect("pairs") {
        map.insert(
            pair[0].as_str().expect("a name").to_owned(),
            strings(&pair[1]),
        );
    }
    map
}

fn skills(value: &Value) -> Vec<PromptSkill> {
    value
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .map(|skill| PromptSkill {
                    name: skill["name"].as_str().expect("name").to_owned(),
                    description: skill["description"]
                        .as_str()
                        .expect("description")
                        .to_owned(),
                    file_path: skill["filePath"].as_str().expect("filePath").to_owned(),
                    disable_model_invocation: skill["disableModelInvocation"]
                        .as_bool()
                        .expect("disableModelInvocation"),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn options_from(value: &Value) -> BuildSystemPromptOptions {
    BuildSystemPromptOptions {
        custom_prompt: value["customPrompt"].as_str().map(str::to_owned),
        force_system_prompt: value["forceSystemPrompt"].as_str().map(str::to_owned),
        selected_tools: value.get("selectedTools").map(strings),
        hidden_tools: value.get("hiddenTools").map(strings).unwrap_or_default(),
        tool_snippets: value.get("toolSnippets").map(ordered).unwrap_or_default(),
        tool_guidelines: value
            .get("toolGuidelines")
            .map(ordered_lists)
            .unwrap_or_default(),
        prompt_guidelines: value
            .get("promptGuidelines")
            .map(strings)
            .unwrap_or_default(),
        append_system_prompt: value["appendSystemPrompt"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
        sections: value.get("sections").map(ordered).unwrap_or_default(),
        cwd: value["cwd"].as_str().expect("cwd").to_owned(),
        context_files: value
            .get("contextFiles")
            .and_then(Value::as_array)
            .map(|files| {
                files
                    .iter()
                    .map(|file| ContextFile {
                        path: file["path"].as_str().expect("path").to_owned(),
                        content: file["content"].as_str().expect("content").to_owned(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        skills: value.get("skills").map(skills).unwrap_or_default(),
    }
}

/// The sections as the fixture records them: name and text, in order.
fn section_pairs(sections: &SystemPromptSections) -> Vec<(String, String)> {
    sections
        .iter()
        .map(|(name, text)| (name.to_owned(), text.clone()))
        .collect()
}

#[test]
fn the_prompt_matches_the_original_for_every_option_set() {
    let data = fixture();
    let package_dir = data["packageDir"].as_str().expect("packageDir");
    for case in data["systemPrompt"]["cases"].as_array().expect("cases") {
        let name = case["name"].as_str().expect("name");
        let options = options_from(&case["options"]);
        let expected_prompt = case["prompt"].as_str().expect("prompt");
        let expected_sections = pairs(&case["sections"]);

        let prompt = build_system_prompt(&options, package_dir).expect("a valid option set");
        assert_eq!(prompt, expected_prompt, "{name}: prompt text");

        let sections =
            build_system_prompt_sections(&options, package_dir).expect("a valid option set");
        assert_eq!(
            section_pairs(&sections),
            expected_sections,
            "{name}: section order and text"
        );

        let state = build_system_prompt_state(&options, package_dir).expect("a valid option set");
        assert_eq!(
            state.content, "",
            "{name}: a structured prompt has no standalone content"
        );
        assert_eq!(
            state.sections.as_ref().map(section_pairs),
            Some(expected_sections),
            "{name}: state sections"
        );
        assert_eq!(
            state.text(),
            expected_prompt,
            "{name}: the state renders as the prompt"
        );
    }
}

#[test]
fn a_forced_prompt_is_opaque_content_without_sections() {
    let data = fixture();
    let package_dir = data["packageDir"].as_str().expect("packageDir");
    for case in data["systemPrompt"]["forced"].as_array().expect("cases") {
        let name = case["name"].as_str().expect("name");
        let options = options_from(&case["options"]);
        let state =
            build_system_prompt_state(&options, package_dir).expect("a forced prompt is valid");
        assert_eq!(
            state.content,
            case["state"]["content"].as_str().expect("content"),
            "{name}: content"
        );
        assert!(
            state.sections.is_none(),
            "{name}: a forced prompt has no sections"
        );
        assert_eq!(
            build_system_prompt(&options, package_dir).expect("a forced prompt is valid"),
            case["prompt"].as_str().expect("prompt"),
            "{name}: rendered prompt"
        );
    }
}

#[test]
fn an_invalid_section_name_is_refused_with_the_original_message() {
    let data = fixture();
    let package_dir = data["packageDir"].as_str().expect("packageDir");
    for case in data["systemPrompt"]["invalid"].as_array().expect("cases") {
        let options = BuildSystemPromptOptions {
            cwd: "/work".to_owned(),
            sections: ordered(&case["sections"]),
            ..BuildSystemPromptOptions::default()
        };
        let error = build_system_prompt_sections(&options, package_dir)
            .expect_err("an invalid section name is refused")
            .to_string();
        assert_eq!(
            error,
            case["error"].as_str().expect("error"),
            "invalid sections {:?}",
            pairs(&case["sections"])
        );
    }
}

#[test]
fn the_section_diff_is_the_original_patch() {
    let data = fixture();
    for case in data["systemPrompt"]["diffs"].as_array().expect("cases") {
        let name = case["name"].as_str().expect("name");
        let mut previous: OrderedMap<Option<String>> = OrderedMap::new();
        for pair in case["previous"].as_array().expect("previous") {
            previous.insert(
                pair[0].as_str().expect("a name").to_owned(),
                pair[1].as_str().map(str::to_owned),
            );
        }
        let current = ordered(&case["current"]);
        let patch = diff_system_prompt_sections(&previous, &current);
        let recorded: Option<Vec<(String, Option<String>)>> =
            case["patch"].as_array().map(|entries| {
                entries
                    .iter()
                    .map(|pair| {
                        (
                            pair[0].as_str().expect("a name").to_owned(),
                            pair[1].as_str().map(str::to_owned),
                        )
                    })
                    .collect()
            });
        let actual = patch.map(|patch| {
            patch
                .iter()
                .map(|(name, text)| (name.to_owned(), text.clone()))
                .collect::<Vec<_>>()
        });
        assert_eq!(actual, recorded, "{name}: patch");
    }
}

#[test]
fn normalization_fills_the_defaults() {
    let data = fixture();
    for case in data["systemPrompt"]["normalized"]
        .as_array()
        .expect("cases")
    {
        let name = case["name"].as_str().expect("name");
        let options = options_from(&case["options"]);
        let NormalizedBuildSystemPromptOptions {
            selected_tools,
            hidden_tools,
            tool_snippets,
            prompt_guidelines,
            append_system_prompt,
            sections,
            cwd,
            context_files,
            skills,
            ..
        } = normalize_build_system_prompt_options(&options);
        let shape = &case["normalized"];
        assert_eq!(
            selected_tools,
            strings(&shape["selectedTools"]),
            "{name}: selectedTools"
        );
        assert_eq!(
            hidden_tools,
            strings(&shape["hiddenTools"]),
            "{name}: hiddenTools"
        );
        assert_eq!(
            tool_snippets
                .iter()
                .map(|(k, v)| (k.to_owned(), v.clone()))
                .collect::<Vec<_>>(),
            pairs(&shape["toolSnippets"]),
            "{name}: toolSnippets"
        );
        assert_eq!(
            prompt_guidelines,
            strings(&shape["promptGuidelines"]),
            "{name}: promptGuidelines"
        );
        assert_eq!(
            append_system_prompt,
            shape["appendSystemPrompt"]
                .as_str()
                .expect("appendSystemPrompt"),
            "{name}: appendSystemPrompt"
        );
        assert_eq!(
            sections
                .iter()
                .map(|(k, v)| (k.to_owned(), v.clone()))
                .collect::<Vec<_>>(),
            pairs(&shape["sections"]),
            "{name}: sections"
        );
        assert_eq!(cwd, shape["cwd"].as_str().expect("cwd"), "{name}: cwd");
        assert_eq!(
            context_files
                .iter()
                .map(|file| (file.path.clone(), file.content.clone()))
                .collect::<Vec<_>>(),
            shape["contextFiles"]
                .as_array()
                .expect("contextFiles")
                .iter()
                .map(|file| (
                    file["path"].as_str().expect("path").to_owned(),
                    file["content"].as_str().expect("content").to_owned(),
                ))
                .collect::<Vec<_>>(),
            "{name}: contextFiles"
        );
        assert_eq!(
            skills
                .iter()
                .map(|skill| skill.name.clone())
                .collect::<Vec<_>>(),
            shape["skills"]
                .as_array()
                .expect("skills")
                .iter()
                .map(|skill| skill["name"].as_str().expect("name").to_owned())
                .collect::<Vec<_>>(),
            "{name}: skills"
        );
    }
}

#[test]
fn the_skills_block_matches_the_original() {
    let data = fixture();
    for case in data["systemPrompt"]["skillPrompt"]
        .as_array()
        .expect("cases")
    {
        let name = case["name"].as_str().expect("name");
        let tool = case["fileReadTool"].as_str().expect("fileReadTool");
        let skills = skills(&case["input"]);
        assert_eq!(
            format_skills_for_prompt(&skills, tool),
            case["text"].as_str().expect("text"),
            "{name}: formatSkillsForPrompt with {tool}"
        );
    }
}

#[test]
fn the_docs_section_uses_the_package_directory() {
    let data = fixture();
    let package_dir = data["packageDir"].as_str().expect("packageDir");
    assert_eq!(
        dpi_coding_agent::config::get_readme_path(package_dir),
        data["docs"]["readme"].as_str().expect("readme")
    );
    assert_eq!(
        dpi_coding_agent::config::get_docs_path(package_dir),
        data["docs"]["docs"].as_str().expect("docs")
    );
    assert_eq!(
        dpi_coding_agent::config::get_examples_path(package_dir),
        data["docs"]["examples"].as_str().expect("examples")
    );
    let options = BuildSystemPromptOptions {
        cwd: "/work".to_owned(),
        ..BuildSystemPromptOptions::default()
    };
    let sections = build_system_prompt_sections(&options, package_dir).expect("valid");
    let docs = sections
        .get("docs")
        .expect("the default prompt documents the harness");
    for key in ["readme", "docs", "examples"] {
        let path = data["docs"][key].as_str().expect("a path");
        assert!(
            docs.contains(path),
            "the docs section names {key} at {path}"
        );
    }
}
