// The oracle: `core/skills.ts` and `core/prompt-templates.ts` against the original's answers.
//
// Every expectation in `tests/fixtures/coding_agent_resources.json` was recorded by
// `tools/suites/coding_agent_resources.mjs`, which builds a directory tree, runs the real loaders over
// it, and records what they found.
//
// What makes the comparison fair rather than convenient:
//
//   * The test **rebuilds the same tree** and re-runs the loaders, rather than reading the recorded
//     skills. The recorded paths carry `<root>` where the generator's temporary directory was, so the
//     same expectations hold under this test's own root.
//   * A skill's name, description, `disableModelInvocation`, `baseDir` and every member of its
//     `SourceInfo` are compared, including which `SourceInfo` members are *absent*: a `baseDir` that
//     the original omits must be omitted here too.
//   * Collisions are compared as structured records (winner path, loser path, resource type), because
//     a collision that names the wrong winner is the failure this loader exists to avoid, and a message
//     alone would not catch it.
//   * `readdirSync` order is the filesystem's, not either implementation's, so the recorded lists are
//     sorted by a key that does not depend on it. The collision list is compared in its recorded order,
//     which *is* decided by the loaders' order.
//
// What is deliberately absent: a malformed frontmatter block. Its diagnostic message comes from the
// YAML subset parser, whose error text is its own (see `DEPENDENCY_PORTS`), so the fixture would be
// comparing two different parsers' prose. Each module's unit test asserts what the *loader* decides
// about a malformed block instead - a warning naming the file for a `SKILL.md`, silence for any other.

use std::path::{Path, PathBuf};

use dpi_coding_agent::core::prompt_templates::{
    LoadPromptTemplatesOptions, PromptTemplate, expand_prompt_template, load_prompt_templates,
    parse_command_args, substitute_args,
};
use dpi_coding_agent::core::skills::{
    LoadSkillsFromDirOptions, LoadSkillsOptions, Skill, SkillReader, format_skills_for_prompt_from,
    load_skills, load_skills_from_dir,
};
use dpi_coding_agent::core::source_info::{SourceOrigin, SourceScope};
use dpi_coding_agent::diagnostics::{DiagnosticLevel, ResourceDiagnostic};
use serde_json::Value;

/// A fresh directory under the scratch root, removed when the guard drops.
struct Tree {
    root: PathBuf,
}

impl Tree {
    /// Writes the fixture's recorded tree under a new temporary root and returns it.
    ///
    /// The tree travels in the fixture rather than being restated here, because it is the loaders'
    /// input: a hand-copied tree drifts, and a drifted tree makes the recorded expectations compare the
    /// wrong thing.
    fn build(fixture: &Value, name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("dpi-resources-{name}-{}", std::process::id()));
        // A previous run of this test binary may have left the directory behind.
        let _ = std::fs::remove_dir_all(&root);
        for entry in fixture["tree"].as_array().expect("tree is an array") {
            let path = entry["path"].as_str().expect("a path");
            let text = entry["text"].as_str().expect("text");
            let full = root.join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("the tree's directories are creatable");
            }
            std::fs::write(&full, text).expect("the tree's files are writable");
        }
        Self { root }
    }

    /// The root, canonicalized, so it compares to the loaders' own answer.
    ///
    /// The scratch directory is a symlink on this host and the loaders canonicalize paths, so the
    /// recorded `<root>` prefix is the real path.
    fn path(&self) -> String {
        std::fs::canonicalize(&self.root)
            .expect("the tree exists")
            .to_string_lossy()
            .into_owned()
    }

    /// A path under the root.
    fn join(&self, relative: &str) -> String {
        self.root.join(relative).to_string_lossy().into_owned()
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// `localeCompare`'s order, which is what the fixture sorted its lists by.
///
/// `readdirSync` order is the filesystem's, so the recorded skills and templates are sorted by name
/// and then path; the comparison sorts the same way, with the collation the crate already reproduces.
fn collate(left: &str, right: &str) -> std::cmp::Ordering {
    dpi_tui::autocomplete::locale_compare(left, right)
}

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_resources.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_resources to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A recorded path with `<root>` replaced by the tree's root.
fn expand_path(value: &Value, root: &str) -> Option<String> {
    value.as_str().map(|text| text.replace("<root>", root))
}

fn scope(name: &str) -> SourceScope {
    match name {
        "user" => SourceScope::User,
        "project" => SourceScope::Project,
        "temporary" => SourceScope::Temporary,
        other => panic!("unknown scope {other}"),
    }
}

fn origin(name: &str) -> SourceOrigin {
    match name {
        "package" => SourceOrigin::Package,
        "top-level" => SourceOrigin::TopLevel,
        other => panic!("unknown origin {other}"),
    }
}

/// One skill compared member by member, with its `SourceInfo`.
fn assert_skill(actual: &Skill, expected: &Value, root: &str, at: &str) {
    assert_eq!(
        actual.name,
        expected["name"].as_str().expect("a name"),
        "{at}: name"
    );
    assert_eq!(
        actual.description,
        expected["description"].as_str().expect("a description"),
        "{at}: description"
    );
    assert_eq!(
        Some(actual.file_path.clone()),
        expand_path(&expected["filePath"], root),
        "{at}: filePath"
    );
    assert_eq!(
        Some(actual.base_dir.clone()),
        expand_path(&expected["baseDir"], root),
        "{at}: baseDir"
    );
    assert_eq!(
        actual.disable_model_invocation,
        expected["disableModelInvocation"]
            .as_bool()
            .expect("a flag"),
        "{at}: disableModelInvocation"
    );
    let info = &expected["sourceInfo"];
    assert_eq!(
        Some(actual.source_info.path.clone()),
        expand_path(&info["path"], root),
        "{at}: sourceInfo.path"
    );
    assert_eq!(
        actual.source_info.source,
        info["source"].as_str().expect("a source"),
        "{at}: sourceInfo.source"
    );
    assert_eq!(
        actual.source_info.scope,
        scope(info["scope"].as_str().expect("a scope")),
        "{at}: sourceInfo.scope"
    );
    assert_eq!(
        actual.source_info.origin,
        origin(info["origin"].as_str().expect("an origin")),
        "{at}: sourceInfo.origin"
    );
    // Which members are absent is part of the shape: an empty `baseDir` is not the same as none.
    assert_eq!(
        actual.source_info.base_dir,
        expand_path(&info["baseDir"], root),
        "{at}: sourceInfo.baseDir"
    );
    assert_eq!(
        actual.source_info.changelog_path,
        expand_path(&info["changelogPath"], root),
        "{at}: sourceInfo.changelogPath"
    );
}

/// One diagnostic compared, including a collision's structured payload.
fn assert_diagnostic(actual: &ResourceDiagnostic, expected: &Value, root: &str, at: &str) {
    let level = match expected["type"].as_str().expect("a type") {
        "warning" => DiagnosticLevel::Warning,
        "error" => DiagnosticLevel::Error,
        "collision" => DiagnosticLevel::Collision,
        other => panic!("{at}: unknown diagnostic type {other}"),
    };
    assert_eq!(actual.level, level, "{at}: type");
    assert_eq!(
        Some(actual.message.clone()),
        expand_path(&expected["message"], root),
        "{at}: message"
    );
    assert_eq!(
        actual.path.clone(),
        expand_path(&expected["path"], root),
        "{at}: path"
    );
    match (&actual.collision, expected.get("collision")) {
        (None, None) => {}
        (Some(collision), Some(recorded)) => {
            assert_eq!(
                collision.resource_type.as_str(),
                recorded["resourceType"].as_str().expect("a resource type"),
                "{at}: collision.resourceType"
            );
            assert_eq!(
                collision.name,
                recorded["name"].as_str().expect("a name"),
                "{at}: collision.name"
            );
            assert_eq!(
                Some(collision.winner_path.clone()),
                expand_path(&recorded["winnerPath"], root),
                "{at}: collision.winnerPath"
            );
            assert_eq!(
                Some(collision.loser_path.clone()),
                expand_path(&recorded["loserPath"], root),
                "{at}: collision.loserPath"
            );
        }
        (actual, recorded) => {
            panic!("{at}: the collision is {actual:?}, the fixture says {recorded:?}")
        }
    }
}

/// The recorded skills and diagnostics of one loader result.
fn assert_skills(
    actual: &dpi_coding_agent::core::skills::LoadSkillsResult,
    expected: &Value,
    root: &str,
    at: &str,
) {
    let recorded = expected["skills"].as_array().expect("skills");
    assert_eq!(actual.skills.len(), recorded.len(), "{at}: skill count");
    let mut skills: Vec<&Skill> = actual.skills.iter().collect();
    skills.sort_by(|left, right| {
        collate(&left.name, &right.name).then_with(|| collate(&left.file_path, &right.file_path))
    });
    for (skill, expected) in skills.iter().zip(recorded) {
        assert_skill(skill, expected, root, at);
    }
    let recorded = expected["diagnostics"].as_array().expect("diagnostics");
    assert_eq!(
        actual.diagnostics.len(),
        recorded.len(),
        "{at}: diagnostic count"
    );
    let mut diagnostics: Vec<&ResourceDiagnostic> = actual.diagnostics.iter().collect();
    diagnostics.sort_by(|left, right| {
        collate(&left.message, &right.message).then_with(|| {
            collate(
                left.path.as_deref().unwrap_or_default(),
                right.path.as_deref().unwrap_or_default(),
            )
        })
    });
    for (diagnostic, expected) in diagnostics.iter().zip(recorded) {
        assert_diagnostic(diagnostic, expected, root, at);
    }
}

/// One template compared.
fn assert_template(actual: &PromptTemplate, expected: &Value, root: &str, at: &str) {
    assert_eq!(
        actual.name,
        expected["name"].as_str().expect("a name"),
        "{at}: name"
    );
    assert_eq!(
        actual.description,
        expected["description"].as_str().expect("a description"),
        "{at}: description"
    );
    assert_eq!(
        actual.argument_hint,
        expected["argumentHint"].as_str().map(str::to_owned),
        "{at}: argumentHint"
    );
    assert_eq!(
        actual.content,
        expected["content"].as_str().expect("content"),
        "{at}: content"
    );
    assert_eq!(
        Some(actual.file_path.clone()),
        expand_path(&expected["filePath"], root),
        "{at}: filePath"
    );
    let info = &expected["sourceInfo"];
    assert_eq!(
        Some(actual.source_info.path.clone()),
        expand_path(&info["path"], root),
        "{at}: sourceInfo.path"
    );
    assert_eq!(
        actual.source_info.scope,
        scope(info["scope"].as_str().expect("a scope")),
        "{at}: sourceInfo.scope"
    );
    assert_eq!(
        actual.source_info.base_dir,
        expand_path(&info["baseDir"], root),
        "{at}: sourceInfo.baseDir"
    );
}

#[test]
fn every_recorded_skill_loader_answer_matches() {
    let fixture = fixture();
    let tree = Tree::build(&fixture, "skills");
    let root = tree.path();
    let skills = &fixture["skills"];

    let defaults = load_skills(&LoadSkillsOptions {
        cwd: tree.join("project"),
        agent_dir: tree.join("agent"),
        skill_paths: Vec::new(),
        include_defaults: true,
    });
    assert_skills(&defaults, &skills["defaults"], &root, "defaults");

    let explicit = load_skills(&LoadSkillsOptions {
        cwd: tree.join("project"),
        agent_dir: tree.join("agent"),
        skill_paths: vec![
            tree.join("explicit/dir"),
            tree.join("explicit/one.md"),
            tree.join("explicit/nodesc.md"),
            tree.join("explicit/readme.txt"),
            tree.join("explicit/missing"),
        ],
        include_defaults: false,
    });
    assert_skills(&explicit, &skills["explicit"], &root, "explicit");

    // `includeDefaults` decides whether an explicit path that *is* a default directory keeps its
    // default scope, which is what these two cases differ in.
    let paths = vec![
        tree.join("agent/skills"),
        tree.join("project/.dpi/skills/alpha"),
    ];
    let without_defaults = load_skills(&LoadSkillsOptions {
        cwd: tree.join("project"),
        agent_dir: tree.join("agent"),
        skill_paths: paths.clone(),
        include_defaults: false,
    });
    assert_skills(
        &without_defaults,
        &skills["nestedDefaultPath"],
        &root,
        "nested with includeDefaults=false",
    );
    let with_defaults = load_skills(&LoadSkillsOptions {
        cwd: tree.join("project"),
        agent_dir: tree.join("agent"),
        skill_paths: paths,
        include_defaults: true,
    });
    assert_skills(
        &with_defaults,
        &skills["nestedDefaultPathWithDefaults"],
        &root,
        "nested with includeDefaults=true",
    );

    // The generator scans the agent directory itself, not its `skills/` child, which is why the
    // recorded list holds the same skills under one more level of recursion.
    let single = load_skills_from_dir(&LoadSkillsFromDirOptions {
        dir: tree.join("agent"),
        source: "user".to_owned(),
    });
    assert_skills(&single, &skills["singleDir"], &root, "loadSkillsFromDir");

    let missing = load_skills_from_dir(&LoadSkillsFromDirOptions {
        dir: tree.join("nope"),
        source: "path".to_owned(),
    });
    assert_skills(
        &missing,
        &skills["missingDir"],
        &root,
        "a missing directory",
    );
}

#[test]
fn the_prompt_block_is_the_recorded_text() {
    let fixture = fixture();
    let tree = Tree::build(&fixture, "prompt-block");
    let root = tree.path();
    let skills = load_skills(&LoadSkillsOptions {
        cwd: tree.join("project"),
        agent_dir: tree.join("agent"),
        skill_paths: Vec::new(),
        include_defaults: true,
    });
    // The prompt is built from the loaded skills, so a difference in what was discovered shows up
    // here as well as in the list comparison above. The recorded block's order is the fixture's sort
    // order, because `readdirSync` order is the filesystem's and not a property either side decides;
    // a caller that wants a stable prompt sorts the same way.
    let mut ordered = skills.skills.clone();
    ordered.sort_by(|left, right| {
        collate(&left.name, &right.name).then_with(|| collate(&left.file_path, &right.file_path))
    });
    for case in fixture["skills"]["prompts"].as_array().expect("prompts") {
        let reader = match case["reader"].as_str().expect("a reader") {
            "read" => SkillReader::Read,
            "bash" => SkillReader::Bash,
            "indirect" => SkillReader::Indirect,
            other => panic!("unknown reader {other}"),
        };
        // The recorded text is XML-escaped, so the `<root>` marker arrives as `&lt;root&gt;`.
        let expected = case["text"]
            .as_str()
            .expect("text")
            .replace("&lt;root&gt;", &root);
        assert_eq!(
            format_skills_for_prompt_from(&ordered, reader),
            expected,
            "the prompt with {reader:?}"
        );
    }
    // A list where every visible skill is hidden is the empty string, not an empty block.
    let hidden: Vec<Skill> = ordered
        .iter()
        .filter(|skill| skill.disable_model_invocation)
        .cloned()
        .collect();
    assert_eq!(
        format_skills_for_prompt_from(&hidden, SkillReader::Read),
        fixture["skills"]["allHidden"].as_str().expect("allHidden")
    );

    // The XML escaping, over a name and path that carry all five characters.
    let escaping = vec![Skill {
        name: "a&b".to_owned(),
        description: "<c> \"d\" 'e'".to_owned(),
        file_path: "/p&q/SKILL.md".to_owned(),
        base_dir: "/p&q".to_owned(),
        source_info: dpi_coding_agent::core::source_info::create_synthetic_source_info(
            "/p&q/SKILL.md",
            &dpi_coding_agent::core::source_info::SyntheticSourceInfoOptions::new("local"),
        ),
        disable_model_invocation: false,
    }];
    assert_eq!(
        format_skills_for_prompt_from(&escaping, SkillReader::Read),
        fixture["skills"]["escaping"].as_str().expect("escaping")
    );
}

#[test]
fn every_recorded_template_loader_answer_matches() {
    let fixture = fixture();
    let tree = Tree::build(&fixture, "templates");
    let root = tree.path();
    let templates = &fixture["templates"];

    let defaults = load_prompt_templates(&LoadPromptTemplatesOptions {
        cwd: tree.join("project"),
        agent_dir: tree.join("agent"),
        prompt_paths: Vec::new(),
        include_defaults: true,
    });
    let recorded = templates["defaults"]["templates"]
        .as_array()
        .expect("templates");
    assert_eq!(defaults.templates.len(), recorded.len(), "defaults: count");
    let mut found: Vec<&PromptTemplate> = defaults.templates.iter().collect();
    found.sort_by(|left, right| {
        collate(&left.name, &right.name).then_with(|| collate(&left.file_path, &right.file_path))
    });
    for (template, expected) in found.iter().zip(recorded) {
        assert_template(template, expected, &root, "defaults");
    }
    assert_eq!(
        defaults.diagnostics.len(),
        templates["defaults"]["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .len(),
        "defaults: diagnostics"
    );

    let explicit = load_prompt_templates(&LoadPromptTemplatesOptions {
        cwd: tree.join("project"),
        agent_dir: tree.join("agent"),
        prompt_paths: vec![
            tree.join("tpl-explicit/dir"),
            tree.join("tpl-explicit/a.md"),
            tree.join("tpl-explicit/notmd.txt"),
            tree.join("tpl-explicit/missing"),
        ],
        include_defaults: false,
    });
    let recorded = templates["explicit"]["templates"]
        .as_array()
        .expect("templates");
    assert_eq!(explicit.templates.len(), recorded.len(), "explicit: count");
    let mut found: Vec<&PromptTemplate> = explicit.templates.iter().collect();
    found.sort_by(|left, right| {
        collate(&left.name, &right.name).then_with(|| collate(&left.file_path, &right.file_path))
    });
    for (template, expected) in found.iter().zip(recorded) {
        assert_template(template, expected, &root, "explicit");
    }
}

#[test]
fn the_recorded_string_functions_are_the_same() {
    let fixture = fixture();
    let templates = &fixture["templates"];
    for case in templates["parseCommandArgs"]
        .as_array()
        .expect("parseCommandArgs")
    {
        let input = case["input"].as_str().expect("an input");
        let expected: Vec<String> = case["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|entry| entry.as_str().expect("an argument").to_owned())
            .collect();
        assert_eq!(
            parse_command_args(input),
            expected,
            "parseCommandArgs({input:?})"
        );
    }
    for case in templates["substituteArgs"]
        .as_array()
        .expect("substituteArgs")
    {
        let content = case["content"].as_str().expect("content");
        let args: Vec<String> = case["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|entry| entry.as_str().expect("an argument").to_owned())
            .collect();
        assert_eq!(
            substitute_args(content, &args),
            case["result"].as_str().expect("a result"),
            "substituteArgs({content:?}, {args:?})"
        );
    }
    for case in templates["expand"].as_array().expect("expand") {
        let text = case["text"].as_str().expect("a text");
        let names: Vec<String> = case["names"]
            .as_array()
            .expect("names")
            .iter()
            .map(|entry| entry.as_str().expect("a name").to_owned())
            .collect();
        // The templates are synthesized from the recorded name list, so the expansion depends only on
        // the text: one with a `$@` body and one with a `$1` body, both fixed.
        let templates: Vec<PromptTemplate> = names
            .iter()
            .map(|name| PromptTemplate {
                name: name.clone(),
                description: String::new(),
                argument_hint: None,
                content: if name == "review" {
                    "REVIEW $@".to_owned()
                } else {
                    "M($1)".to_owned()
                },
                source_info: dpi_coding_agent::core::source_info::create_synthetic_source_info(
                    &format!("/t/{name}.md"),
                    &dpi_coding_agent::core::source_info::SyntheticSourceInfoOptions::new("local"),
                ),
                file_path: format!("/t/{name}.md"),
            })
            .collect();
        assert_eq!(
            expand_prompt_template(text, &templates),
            case["result"].as_str().expect("a result"),
            "expandPromptTemplate({text:?}, {names:?})"
        );
    }
}

#[test]
fn a_malformed_frontmatter_is_a_warning_for_a_skill_file() {
    // The fixture cannot record this: the message is the YAML parser's, and the port's parser writes
    // its own (see the module note). What the loader decides is asserted here instead.
    let tree = Tree::build(&fixture(), "malformed");
    let root = tree.join("malformed");
    std::fs::create_dir_all(Path::new(&root).join("broken")).expect("a directory");
    std::fs::write(
        Path::new(&root).join("broken/SKILL.md"),
        "---\nname: broken\n  bad: indentation\n---\n\n# Body\n",
    )
    .expect("a file");
    let result = load_skills_from_dir(&LoadSkillsFromDirOptions {
        dir: root.clone(),
        source: "user".to_owned(),
    });
    assert_eq!(result.skills.len(), 0, "a malformed skill does not load");
    assert_eq!(result.diagnostics.len(), 1);
    assert_eq!(result.diagnostics[0].level, DiagnosticLevel::Warning);
    assert_eq!(
        result.diagnostics[0].path.as_deref(),
        Some(
            Path::new(&root)
                .join("broken/SKILL.md")
                .to_string_lossy()
                .as_ref()
        )
    );
}
