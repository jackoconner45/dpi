// The system prompt: its ordered, independently replaceable sections, and the text they render as.
//
// `core/system-prompt.ts`. The prompt is not a string with placeholders; it is a record of named
// sections that the transcript carries, so a change mid-conversation can be sent as a patch of the
// sections that changed (`diffSystemPromptSections`). Four decisions are worth stating:
//
//   * **Section order is insertion order, and `preamble` is untagged.** Every other section is
//     wrapped in `<name>…</name>` so the model can match a later update to the text it updates.
//   * **`customPrompt` replaces the preamble *and* the tool set, rules and docs.** A user who
//     supplies a prompt gets exactly that prompt plus the append/context/skills/cwd sections; the
//     original sets none of the built-in ones in that branch.
//   * **A hidden tool is left out of the tool list and the rules**, because its declaration is
//     absent from the request. Skills survive it: the reader may still be reachable through another
//     tool, in which case the hint names no tool (`indirect`).
//   * **Rules are deduplicated after trimming**, so a guideline a tool repeats verbatim does not
//     appear twice.
//
// ## The docs paths
//
// The `docs` section embeds the package's README, docs and examples paths, which the original reads
// from `config.ts` at module load. The crate does not know where it was installed, so `package_dir`
// is a parameter, as it is for [`crate::config::get_docs_path`] itself.
//
// ## Skills
//
// `formatSkillsForPrompt` belongs to `core/skills.ts`, which this crate ports as `core::skills`
// (discovery, frontmatter, deduplication). The formatter itself stays here because the prompt is its
// only consumer and `core::skills::format_skills_for_prompt_from` adapts a loaded `Skill` to it;
// [`PromptSkill`] is `skills.ts`'s `Skill` restricted to the members the formatter reads.

use dpi_ai_core::message::{SystemContent, SystemRole};
use dpi_ai_core::text::system_message_text;
use dpi_ai_core::{Extra, JsNumber, OrderedMap, SystemMessage};

use crate::core::agent_session::seams::ContextFile;

/// A named section's text, keyed by the section's name: `SystemPromptSections`.
///
/// A `Record<string, string>` in the original, so insertion order is property order for the names the
/// prompt uses (all match `^[a-z][a-z0-9_-]*$`, so none is integer-like). [`OrderedMap`] gives that
/// order and the by-name lookup a patch needs.
pub type SystemPromptSections = OrderedMap<String>;

/// `BuildSystemPromptOptions`: what a caller may supply, every member optional except `cwd`.
///
/// `selected_tools` is the one `Option` whose empty value is meaningful: `None` means the original's
/// default `[read, bash, edit, write]`, while `Some(vec![])` means "no tools". The other collections
/// default to empty, so they need no `Option`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BuildSystemPromptOptions {
    /// Custom system prompt (replaces the default preamble, tools, rules and docs).
    pub custom_prompt: Option<String>,
    /// Exact full prompt replacement set by a `before_agent_start` handler.
    pub force_system_prompt: Option<String>,
    /// Tools to include in the prompt. `None` means `[read, bash, edit, write]`.
    pub selected_tools: Option<Vec<String>>,
    /// Selected tools whose declarations requests leave out, so the prompt leaves them out too.
    pub hidden_tools: Vec<String>,
    /// One-line tool snippets keyed by tool name: `ToolDefinition::prompt_snippet`.
    pub tool_snippets: OrderedMap<String>,
    /// Guideline bullets contributed by each tool: `ToolDefinition::prompt_guidelines`.
    pub tool_guidelines: OrderedMap<Vec<String>>,
    /// Additional bullets appended to the default rules.
    pub prompt_guidelines: Vec<String>,
    /// Text appended from user configuration before project context, skills and cwd.
    pub append_system_prompt: String,
    /// Additional XML-wrapped sections keyed by tag name.
    pub sections: OrderedMap<String>,
    /// Working directory.
    pub cwd: String,
    /// Pre-loaded context files.
    pub context_files: Vec<ContextFile>,
    /// Pre-loaded skills.
    pub skills: Vec<PromptSkill>,
}

/// `NormalizedBuildSystemPromptOptions`: the same options with defaults applied and every collection
/// present.
///
/// The original keeps two types so a caller can tell "not supplied" from "supplied empty"; after
/// normalisation only `selected_tools` needs that distinction, which is why it is the only collection
/// that is an `Option` in [`BuildSystemPromptOptions`] alone.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NormalizedBuildSystemPromptOptions {
    /// Custom system prompt, when one was supplied.
    pub custom_prompt: Option<String>,
    /// Forced prompt, when a handler set one.
    pub force_system_prompt: Option<String>,
    /// Tools the prompt lists.
    pub selected_tools: Vec<String>,
    /// Selected tools whose declarations are absent.
    pub hidden_tools: Vec<String>,
    /// One-line tool snippets by tool name.
    pub tool_snippets: OrderedMap<String>,
    /// Guideline bullets by tool name.
    pub tool_guidelines: OrderedMap<Vec<String>>,
    /// Extra bullets appended to the rules.
    pub prompt_guidelines: Vec<String>,
    /// Text appended before the context, skills and cwd sections.
    pub append_system_prompt: String,
    /// Extra XML-wrapped sections.
    pub sections: OrderedMap<String>,
    /// Working directory.
    pub cwd: String,
    /// Pre-loaded context files.
    pub context_files: Vec<ContextFile>,
    /// Pre-loaded skills.
    pub skills: Vec<PromptSkill>,
}

impl NormalizedBuildSystemPromptOptions {
    /// The same options as a [`BuildSystemPromptOptions`], which is what the builders take.
    ///
    /// A normalized value has nothing absent, so every `Option`-shaped member becomes `Some`.
    #[must_use]
    pub fn as_options(&self) -> BuildSystemPromptOptions {
        BuildSystemPromptOptions {
            custom_prompt: self.custom_prompt.clone(),
            force_system_prompt: self.force_system_prompt.clone(),
            selected_tools: Some(self.selected_tools.clone()),
            hidden_tools: self.hidden_tools.clone(),
            tool_snippets: self.tool_snippets.clone(),
            tool_guidelines: self.tool_guidelines.clone(),
            prompt_guidelines: self.prompt_guidelines.clone(),
            append_system_prompt: self.append_system_prompt.clone(),
            sections: self.sections.clone(),
            cwd: self.cwd.clone(),
            context_files: self.context_files.clone(),
            skills: self.skills.clone(),
        }
    }
}

/// A skill as the prompt lists it: `core/skills.ts`'s `Skill`, restricted to the members
/// [`format_skills_for_prompt`] reads.
///
/// The loader's `baseDir` and `sourceInfo` are absent because the formatter never reads them; the
/// session's [`crate::core::agent_session::Skill`] is a different, narrower view that carries
/// `baseDir` and not `disableModelInvocation`, which is the flag that decides visibility here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptSkill {
    /// The name the `<name>` element carries.
    pub name: String,
    /// The description the model matches a task against.
    pub description: String,
    /// The skill file's absolute path, which the model is told to read.
    pub file_path: String,
    /// Excluded from the prompt; reachable only as `/skill:name`.
    pub disable_model_invocation: bool,
}

/// Why a prompt could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemPromptError {
    /// A custom section's tag name is not a valid section name.
    ///
    /// The original throws `Invalid system prompt section name: ${name}`; a name that does not match
    /// `^[a-z][a-z0-9_-]*$`, or that is `preamble`, would produce a tag the model cannot match.
    InvalidSectionName {
        /// The offending name, as supplied.
        name: String,
    },
}

impl std::fmt::Display for SystemPromptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SystemPromptError::InvalidSectionName { name } => {
                write!(formatter, "Invalid system prompt section name: {name}")
            }
        }
    }
}

impl std::error::Error for SystemPromptError {}

/// The complete prompt state for one request, `buildSystemPromptState`'s answer.
///
/// A forced prompt is opaque and lives in `content` with no sections; otherwise `content` is empty
/// and the sections carry the prompt, which is what the transcript records.
#[derive(Clone, Debug, PartialEq)]
pub struct SystemPromptState {
    /// The prompt text that stands on its own, or empty when `sections` carries the prompt.
    pub content: String,
    /// The named sections, when the prompt is structured.
    pub sections: Option<SystemPromptSections>,
}

impl SystemPromptState {
    /// The prompt as the transcript's system message renders it.
    ///
    /// The same rule as `getSystemMessageText`: the content, then each section's text, empty parts
    /// dropped, joined with a blank line.
    #[must_use]
    pub fn text(&self) -> String {
        let mut message = SystemMessage {
            role: SystemRole::System,
            content: SystemContent::Text(self.content.clone()),
            sections: None,
            tools_added: None,
            tools_removed: None,
            timestamp: JsNumber::from(0i64),
            extra: Extra::new(),
        };
        if let Some(sections) = &self.sections {
            let mut map = OrderedMap::new();
            for (name, text) in sections.iter() {
                map.insert(name, Some(text.clone()));
            }
            message.sections = Some(map);
        }
        system_message_text(&message)
    }
}

/// `normalizeBuildSystemPromptOptions`: fill the defaults and copy every collection.
#[must_use]
pub fn normalize_build_system_prompt_options(
    input: &BuildSystemPromptOptions,
) -> NormalizedBuildSystemPromptOptions {
    NormalizedBuildSystemPromptOptions {
        custom_prompt: input.custom_prompt.clone(),
        force_system_prompt: input.force_system_prompt.clone(),
        selected_tools: input.selected_tools.clone().unwrap_or_else(|| {
            ["read", "bash", "edit", "write"]
                .iter()
                .map(|name| (*name).to_owned())
                .collect()
        }),
        hidden_tools: input.hidden_tools.clone(),
        tool_snippets: input.tool_snippets.clone(),
        tool_guidelines: input.tool_guidelines.clone(),
        prompt_guidelines: input.prompt_guidelines.clone(),
        append_system_prompt: input.append_system_prompt.clone(),
        sections: input.sections.clone(),
        cwd: input.cwd.clone(),
        context_files: input.context_files.clone(),
        skills: input.skills.clone(),
    }
}

/// `renderProjectContext`: the header plus one `<project_instructions>` block per file.
fn render_project_context(context_files: &[ContextFile]) -> String {
    let mut blocks = vec!["Project-specific instructions and guidelines:".to_owned()];
    for file in context_files {
        blocks.push(format!(
            "<project_instructions path=\"{}\">\n{}\n</project_instructions>",
            file.path, file.content
        ));
    }
    blocks.join("\n\n")
}

/// `buildRules`: the tool-derived bullets, deduplicated after trimming.
fn build_rules(
    selected_tools: &[String],
    tool_guidelines: &OrderedMap<Vec<String>>,
    prompt_guidelines: &[String],
) -> String {
    let mut rules: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut add_rule = |rule: &str| {
        let normalized = js_trim(rule).to_owned();
        if normalized.is_empty() || seen.contains(&normalized) {
            return;
        }
        seen.push(normalized.clone());
        rules.push(normalized);
    };

    let has_bash = selected_tools.iter().any(|name| name == "bash");
    let has_power_shell = selected_tools.iter().any(|name| name == "powershell");
    let has_grep = selected_tools.iter().any(|name| name == "grep");
    let has_find = selected_tools.iter().any(|name| name == "find");
    let has_ls = selected_tools.iter().any(|name| name == "ls");

    if (has_bash || has_power_shell) && !has_grep && !has_find && !has_ls {
        if has_bash && has_power_shell {
            add_rule(
                "Use bash or PowerShell for file operations like listing, searching, and finding files",
            );
        } else if has_power_shell {
            add_rule(
                "Use PowerShell for file operations like listing, searching, and finding files",
            );
        } else {
            add_rule("Use bash for file operations like ls, rg, find");
        }
    }

    for name in selected_tools {
        if let Some(guidelines) = tool_guidelines.get(name) {
            for rule in guidelines {
                add_rule(rule);
            }
        }
    }
    for rule in prompt_guidelines {
        add_rule(rule);
    }
    add_rule("Be concise in your responses");
    add_rule("Show file paths clearly when working with files");
    rules
        .iter()
        .map(|rule| format!("- {rule}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `buildSystemPromptSections`: the ordered sections, each ready to be stored or patched.
///
/// `package_dir` is the installed package root the `docs` section's three paths resolve against.
///
/// # Errors
///
/// [`SystemPromptError::InvalidSectionName`] when a custom section's name would produce a tag the
/// model cannot match.
pub fn build_system_prompt_sections(
    input: &BuildSystemPromptOptions,
    package_dir: &str,
) -> Result<SystemPromptSections, SystemPromptError> {
    let options = normalize_build_system_prompt_options(input);

    // Validation comes first, in property order, so the reported name is the one the original
    // reports when several are wrong (integer-like names come before the rest in JavaScript).
    for (name, _) in options.sections.iter_in_property_order() {
        if !is_section_name(name) || name == "preamble" {
            return Err(SystemPromptError::InvalidSectionName {
                name: name.to_owned(),
            });
        }
    }

    let declared_tools: Vec<String> = options
        .selected_tools
        .iter()
        .filter(|name| !options.hidden_tools.contains(name))
        .cloned()
        .collect();
    // Insertion order is the prompt's order; a later assignment to an existing name keeps its place,
    // which is what the original's `promptSections[name] = …` does.
    let mut prompt_sections: SystemPromptSections = OrderedMap::new();
    match &options.custom_prompt {
        Some(custom) if !custom.is_empty() => {
            prompt_sections.insert("preamble", custom.clone());
        }
        _ => {
            prompt_sections.insert(
                "preamble",
                "You are a coding assistant running inside dpi, a coding agent harness. Help users \
                 inspect files, run commands, and modify code."
                    .to_owned(),
            );
            let visible_tools: Vec<&String> = declared_tools
                .iter()
                .filter(|name| {
                    options
                        .tool_snippets
                        .get(name)
                        .is_some_and(|snippet| !snippet.is_empty())
                })
                .collect();
            let tools = if visible_tools.is_empty() {
                "(none)".to_owned()
            } else {
                visible_tools
                    .iter()
                    .map(|name| {
                        format!(
                            "- {name}: {}",
                            options
                                .tool_snippets
                                .get(name)
                                .expect("filtered for a snippet")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            prompt_sections.insert(
                "tools",
                format!("{tools}\n\nAdditional tools may be available."),
            );
            prompt_sections.insert(
                "rules",
                build_rules(
                    &declared_tools,
                    &options.tool_guidelines,
                    &options.prompt_guidelines,
                ),
            );
            prompt_sections.insert(
                "docs",
                format!(
                    "dpi documentation (read only when the user asks about the harness itself, its SDK, extensions, themes, skills, or TUI):\n\
- Main documentation: {}\n\
- Additional docs: {}\n\
- Examples: {} (extensions, custom tools, SDK)\n\
- When reading dpi docs or examples, resolve docs/... under Additional docs and examples/... under Examples, not the current working directory\n\
- When asked about: extensions (docs/extensions.md, examples/extensions/), themes (docs/themes.md), skills (docs/skills.md), prompt templates (docs/prompt-templates.md), TUI components (docs/tui.md), keybindings (docs/keybindings.md), SDK integrations (docs/sdk.md), custom providers (docs/custom-provider.md), adding models (docs/models.md), packages (docs/packages.md), environment variables (docs/environment-variables.md), MCP servers (docs/mcp.md), codemode scripts and non-LLM models such as classifiers and image models (docs/codemode.md)\n\
- Before implementing harness changes, read the relevant docs and examples in full, following related cross-references.",
                    crate::config::get_readme_path(package_dir),
                    crate::config::get_docs_path(package_dir),
                    crate::config::get_examples_path(package_dir),
                ),
            );
        }
    }

    if !options.append_system_prompt.is_empty() {
        prompt_sections.insert("addendum", options.append_system_prompt.clone());
    }
    if !options.context_files.is_empty() {
        prompt_sections.insert(
            "project_context",
            render_project_context(&options.context_files),
        );
    }
    // A hidden reader is still reachable through another tool, so skills stay but the hint names no
    // tool.
    let readers = ["read", "bash"];
    let skill_file_read_tool = readers
        .iter()
        .find(|tool| declared_tools.iter().any(|name| name == *tool))
        .map(|tool| (*tool).to_owned())
        .or_else(|| {
            readers
                .iter()
                .any(|tool| options.selected_tools.iter().any(|name| name == tool))
                .then(|| "indirect".to_owned())
        });
    if let Some(reader) = &skill_file_read_tool
        && !options.skills.is_empty()
    {
        let skills_prompt = js_trim(&format_skills_for_prompt(&options.skills, reader)).to_owned();
        if !skills_prompt.is_empty() {
            prompt_sections.insert("skills", skills_prompt);
        }
    }
    prompt_sections.insert("cwd", options.cwd.replace('\\', "/"));
    for (name, content) in options.sections.iter_in_property_order() {
        if !content.is_empty() {
            prompt_sections.insert(name, content.clone());
        }
    }

    let mut sections: SystemPromptSections = OrderedMap::new();
    let preamble = prompt_sections
        .get("preamble")
        .expect("every prompt has a preamble")
        .clone();
    sections.insert("preamble", preamble);
    for (name, content) in prompt_sections.iter() {
        if name == "preamble" {
            continue;
        }
        sections.insert(name, format!("<{name}>\n{content}\n</{name}>"));
    }
    Ok(sections)
}

/// `buildSystemPromptState`: a forced prompt as opaque content, else the structured sections.
///
/// # Errors
///
/// [`SystemPromptError::InvalidSectionName`] from [`build_system_prompt_sections`].
pub fn build_system_prompt_state(
    input: &BuildSystemPromptOptions,
    package_dir: &str,
) -> Result<SystemPromptState, SystemPromptError> {
    if let Some(forced) = &input.force_system_prompt {
        return Ok(SystemPromptState {
            content: forced.clone(),
            sections: None,
        });
    }
    Ok(SystemPromptState {
        content: String::new(),
        sections: Some(build_system_prompt_sections(input, package_dir)?),
    })
}

/// `buildSystemPrompt`: the prompt text, rendered exactly as the transcript replays it.
///
/// # Errors
///
/// [`SystemPromptError::InvalidSectionName`] from [`build_system_prompt_sections`].
pub fn build_system_prompt(
    input: &BuildSystemPromptOptions,
    package_dir: &str,
) -> Result<String, SystemPromptError> {
    Ok(build_system_prompt_state(input, package_dir)?.text())
}

/// `diffSystemPromptSections`: the patch that turns `previous` into `current`, or `None`.
///
/// `previous` is what the transcript's leading system message carries, so it is the model's current
/// view; a section it has that `current` lacks is removed with `None`. The patch's order is the
/// original's: changed sections in current order, then removals in previous order.
#[must_use]
pub fn diff_system_prompt_sections(
    previous: &OrderedMap<Option<String>>,
    current: &SystemPromptSections,
) -> Option<OrderedMap<Option<String>>> {
    let mut patch: OrderedMap<Option<String>> = OrderedMap::new();
    for (name, text) in current.iter_in_property_order() {
        if previous.get(name) != Some(&Some(text.clone())) {
            patch.insert(name, Some(text.clone()));
        }
    }
    for (name, _) in previous.iter_in_property_order() {
        if current.get(name).is_none() {
            patch.insert(name, None);
        }
    }
    (!patch.is_empty()).then_some(patch)
}

/// `formatSkillsForPrompt`: the `<available_skills>` block, or an empty string when nothing visible.
///
/// `file_read_tool` names the tool that loads a skill file; `indirect` names none, for a reader
/// reachable only through another tool. Skills with `disableModelInvocation` are left out: they can
/// only be invoked explicitly as `/skill:name`.
#[must_use]
pub fn format_skills_for_prompt(skills: &[PromptSkill], file_read_tool: &str) -> String {
    let visible: Vec<&PromptSkill> = skills
        .iter()
        .filter(|skill| !skill.disable_model_invocation)
        .collect();
    if visible.is_empty() {
        return String::new();
    }

    let mut lines = vec![
        String::new(),
        String::new(),
        "The following skills provide specialized instructions for specific tasks.".to_owned(),
        match file_read_tool {
            "read" => "Use the read tool to load a skill's file when the task matches its description.",
            "bash" => "Use bash to load a skill's file when the task matches its description.",
            _ => "Load a skill's file when the task matches its description.",
        }
        .to_owned(),
        "Resolve relative paths against the skill's directory (parent of SKILL.md). Use absolute paths in tool calls."
            .to_owned(),
        String::new(),
        "<available_skills>".to_owned(),
    ];
    for skill in visible {
        lines.push("  <skill>".to_owned());
        lines.push(format!("    <name>{}</name>", escape_xml(&skill.name)));
        lines.push(format!(
            "    <description>{}</description>",
            escape_xml(&skill.description)
        ));
        lines.push(format!(
            "    <location>{}</location>",
            escape_xml(&skill.file_path)
        ));
        lines.push("  </skill>".to_owned());
    }
    lines.push("</available_skills>".to_owned());
    lines.join("\n")
}

/// `escapeXml`: the five replacements, in the original's order (`&` first, so it does not double-escape).
fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// `SYSTEM_PROMPT_SECTION_NAME`: `^[a-z][a-z0-9_-]*$`.
fn is_section_name(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    characters.all(|character| {
        character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || character == '_'
            || character == '-'
    })
}

/// `String.prototype.trim`, whose whitespace set is not `char::is_whitespace`.
fn js_trim(text: &str) -> &str {
    text.trim_matches(crate::text::is_js_whitespace)
}
