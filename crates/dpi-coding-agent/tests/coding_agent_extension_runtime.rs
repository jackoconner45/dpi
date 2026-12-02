// The session-facing extension runtime: registered tools, commands and flag values.
//
// Each test drives one mechanism through the same seam a host uses - `ExtensionRuntime::registered_tools`,
// `commands` and `flag_values` - against a real QuickJS extension written to a temporary directory.
// The shape of each answer is compared with the original: a tool's result is the extension's own
// `{ content, details }`, a command's handler runs on the extension's thread and reports through
// `ctx.ui.notify`, and a flag's effective value is its default until the command line overrides it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dpi_agent::ToolExecution;
use dpi_ai_core::{CancelToken, JsonValue};
use dpi_coding_agent::core::agent_session::extensions::{ExtensionRuntime, RegisteredCommand};
use dpi_coding_agent::core::agent_session::tools::{ToolFilters, ToolRegistry, ToolSource};
use dpi_coding_agent::core::extensions::runner::ExtensionRunner;
use dpi_coding_agent::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use dpi_coding_agent::extensions::ExtensionHost;
use dpi_coding_agent::extensions::ExtensionMode;
use dpi_coding_agent::extensions::builtin::{
    BUILTIN_EXTENSIONS, BuiltinActions, builtin_tool_definitions, take_builtin_paths,
    unimplemented_builtin,
};

/// The fixture extension: two flags, two tools, two commands.
///
/// `probe` is the happy path of each mechanism; `explode` throws from the extension's own thread, which
/// is the case that must become a tool error and a reported command failure rather than a panic.
const PROBE_SOURCE: &str = r#"
export default function (dpi) {
	dpi.registerFlag("greeting", {
		description: "How the probe greets",
		type: "string",
		default: "hello",
	});
	dpi.registerFlag("verbose", { type: "boolean", default: false });

	dpi.registerTool({
		name: "probe",
		label: "Probe",
		description: "Return the probe payload",
		parameters: { type: "object", properties: { word: { type: "string" } }, additionalProperties: false },
		promptSnippet: "Probe the extension bridge",
		promptGuidelines: ["Call probe when the user says probe."],
		execute: async (id, params) => ({
			content: [{ type: "text", text: `probe-ok:${params.word || "none"}:${dpi.getFlag("greeting")}` }],
			details: { word: params.word || null },
		}),
	});

	dpi.registerTool({
		name: "explode",
		label: "Explode",
		description: "Throw from the tool body",
		parameters: { type: "object", properties: {}, additionalProperties: false },
		execute: async () => {
			throw new Error("tool exploded");
		},
	});

	dpi.registerCommand("probe", {
		description: "Report the flag the command reads",
		handler: async (args, ctx) => {
			ctx.ui.notify(`probe ran with: ${args} greeting=${dpi.getFlag("greeting")} verbose=${dpi.getFlag("verbose")}`);
		},
	});

	dpi.registerCommand("explode", {
		description: "Throw from the command handler",
		handler: async () => {
			throw new Error("command exploded");
		},
	});
}
"#;

/// A directory two tests share, removed when the last of them is done with it.
struct Fixture {
    root: PathBuf,
    path: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "dpi-extension-runtime-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let extensions = root.join("agent").join("extensions");
        std::fs::create_dir_all(&extensions).expect("the fixture directory");
        let path = extensions.join("probe.ts");
        std::fs::write(&path, PROBE_SOURCE).expect("the fixture extension");
        Self { root, path }
    }

    fn agent_dir(&self) -> PathBuf {
        self.root.join("agent")
    }

    fn binding(&self) -> ExtensionRuntimeBinding {
        ExtensionRuntimeBinding::from_paths_in(
            &self.root.join("project"),
            &self.agent_dir(),
            ExtensionMode::Print,
            &[self.path.to_string_lossy().into_owned()],
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The host a command's handler reads, as a session supplies one.
struct TestHost {
    cwd: String,
}

impl ExtensionHost for TestHost {
    fn mode(&self) -> ExtensionMode {
        ExtensionMode::Print
    }

    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn is_idle(&self) -> bool {
        true
    }

    fn is_project_trusted(&self) -> bool {
        true
    }
}

fn host(root: &Path) -> TestHost {
    TestHost {
        cwd: root.to_string_lossy().into_owned(),
    }
}

fn command<'a>(commands: &'a [RegisteredCommand], name: &str) -> &'a RegisteredCommand {
    commands
        .iter()
        .find(|command| command.name == name)
        .unwrap_or_else(|| panic!("no command named {name}"))
}

/// Every tool the extension registered reaches the session, declared with the prompt metadata it gave.
#[test]
fn a_registered_tool_is_a_session_tool_carrying_its_prompt_metadata() {
    let fixture = Fixture::new("tool-declaration");
    let binding = fixture.binding();
    assert!(
        binding.load_errors().is_empty(),
        "{:?}",
        binding.load_errors()
    );

    let tools = binding.registered_tools();
    let probe = tools
        .iter()
        .find(|tool| tool.name() == "probe")
        .expect("the extension's tool is registered");
    assert_eq!(probe.tool.description(), "Return the probe payload");
    assert_eq!(probe.tool.label(), "Probe");
    assert_eq!(
        probe.prompt_snippet.as_deref(),
        Some("Probe the extension bridge")
    );
    assert_eq!(
        probe.prompt_guidelines,
        ["Call probe when the user says probe."]
    );
    assert_eq!(probe.exposure.as_str(), "direct");
    // The parameters schema is the extension's own, not a rebuilt approximation. Compared as parsed
    // JSON because the port's object type keeps members ordered, not in the extension's order.
    assert_eq!(
        serde_json::to_value(&probe.tool.declaration().parameters).expect("a schema"),
        serde_json::json!({
            "type": "object",
            "properties": { "word": { "type": "string" } },
            "additionalProperties": false,
        })
    );
    assert_eq!(
        probe.source,
        dpi_coding_agent::core::agent_session::tools::ToolSource::Extension(
            fixture.path.to_string_lossy().into_owned()
        )
    );
}

/// Calling a registered tool runs the extension's `execute` and returns its result as a tool result.
#[tokio::test]
async fn calling_a_registered_tool_returns_the_extensions_json_result() {
    let fixture = Fixture::new("tool-call");
    let binding = fixture.binding();
    let tools = binding.registered_tools();
    let probe = tools
        .iter()
        .find(|tool| tool.name() == "probe")
        .expect("the extension's tool is registered");

    let result = probe
        .tool
        .execute(ToolExecution {
            tool_call_id: "call-1",
            arguments: JsonValue::parse(r#"{"word":"towel"}"#).expect("arguments"),
            signal: CancelToken::new(),
            on_update: None,
        })
        .await
        .expect("the tool answers");

    assert_eq!(result.text_content(), "probe-ok:towel:hello");
    assert_eq!(
        result.details.map(|details| details.to_json_text()),
        Some(r#"{"word":"towel"}"#.to_owned())
    );
    assert_eq!(result.is_error, None);
}

/// A tool whose `execute` throws is a tool failure whose message is the extension's, not a panic.
#[tokio::test]
async fn a_throwing_tool_surfaces_as_a_tool_failure() {
    let fixture = Fixture::new("tool-throw");
    let binding = fixture.binding();
    let tools = binding.registered_tools();
    let explode = tools
        .iter()
        .find(|tool| tool.name() == "explode")
        .expect("the throwing tool is registered");

    let failure = explode
        .tool
        .execute(ToolExecution {
            tool_call_id: "call-2",
            arguments: JsonValue::Object(dpi_ai_core::JsonObject::new()),
            signal: CancelToken::new(),
            on_update: None,
        })
        .await
        .expect_err("a throwing tool fails");

    assert_eq!(failure.message, "tool exploded");
}

/// A registered command's handler runs on the extension's thread, and what it reports is observable.
#[tokio::test]
async fn a_registered_command_runs_the_extensions_handler() {
    let fixture = Fixture::new("command");
    let binding = fixture.binding();
    let host = host(&fixture.root);
    let commands = binding.commands();
    let probe = command(&commands, "probe");
    assert_eq!(probe.description, "Report the flag the command reads");
    assert_eq!(probe.source, "extension");
    // The command carries the extension's own provenance, as `RegisteredCommand.sourceInfo` does.
    assert_eq!(probe.source_info.path, fixture.path.to_string_lossy());
    assert_eq!(probe.source_info.source, "auto");
    assert_eq!(probe.source_info.scope.as_str(), "user");
    assert!(!probe.source_info.path.starts_with("<extension:"));

    let result = (probe.handler)("towel".to_owned(), &host).await;
    assert_eq!(result, Ok(()));
    let notifications = binding.notifications();
    assert_eq!(
        notifications
            .last()
            .map(|notification| notification.message.as_str()),
        Some("probe ran with: towel greeting=hello verbose=false")
    );
}

/// A command whose handler throws reports the failure rather than panicking the caller.
#[tokio::test]
async fn a_throwing_command_reports_its_failure() {
    let fixture = Fixture::new("command-throw");
    let binding = fixture.binding();
    let host = host(&fixture.root);
    let commands = binding.commands();
    let explode = command(&commands, "explode");

    let result = (explode.handler)(String::new(), &host).await;
    assert_eq!(result, Err("command exploded".to_owned()));
}

/// `flag_values()` is the effective map: a declared default, then the command line's override.
#[test]
fn flag_values_report_defaults_and_overrides() {
    let fixture = Fixture::new("flags");
    let binding = fixture.binding();

    let values: BTreeMap<String, JsonValue> = binding.flag_values().into_iter().collect();
    assert_eq!(values.get("greeting"), Some(&JsonValue::from("hello")));
    assert_eq!(values.get("verbose"), Some(&JsonValue::from(false)));

    let mut overrides = BTreeMap::new();
    overrides.insert("greeting".to_owned(), JsonValue::from("hi"));
    overrides.insert("verbose".to_owned(), JsonValue::from(true));
    let diagnostics = binding.apply_flag_values(Some(&overrides));
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    let values: BTreeMap<String, JsonValue> = binding.flag_values().into_iter().collect();
    assert_eq!(values.get("greeting"), Some(&JsonValue::from("hi")));
    assert_eq!(values.get("verbose"), Some(&JsonValue::from(true)));
}

/// A string flag's value reaches the extension: the default first, then the override.
#[tokio::test]
async fn a_string_flag_reaches_the_extension_and_a_cli_override_wins() {
    let fixture = Fixture::new("flags-read");
    let binding = fixture.binding();
    let host = host(&fixture.root);

    let read = |commands: &[RegisteredCommand]| command(commands, "probe").handler.clone();
    let probe = read(&binding.commands());
    assert_eq!((probe)("a".to_owned(), &host).await, Ok(()));

    let mut overrides = BTreeMap::new();
    overrides.insert("greeting".to_owned(), JsonValue::from("bonjour"));
    let diagnostics = binding.apply_flag_values(Some(&overrides));
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let probe = read(&binding.commands());
    assert_eq!((probe)("b".to_owned(), &host).await, Ok(()));

    let messages: Vec<String> = binding
        .notifications()
        .into_iter()
        .map(|notification| notification.message)
        .collect();
    assert_eq!(
        messages,
        [
            "probe ran with: a greeting=hello verbose=false",
            "probe ran with: b greeting=bonjour verbose=false",
        ]
    );
}

/// The runner's resolved command list names the extension each command came from.
#[test]
fn the_resolved_command_list_carries_the_owning_extension() {
    let fixture = Fixture::new("owner");
    let path = fixture.path.to_string_lossy().into_owned();
    let mut runner = ExtensionRunner::new(fixture.root.to_string_lossy().into_owned());
    runner
        .add_scripted("probe", path.clone(), PROBE_SOURCE)
        .expect("the extension loads");

    let commands = runner.registered_commands();
    assert_eq!(
        commands
            .iter()
            .map(|command| command.name.as_str())
            .collect::<Vec<_>>(),
        ["probe", "explode"]
    );
    for command in &commands {
        assert_eq!(command.owner, path);
        assert_eq!(command.invocation_name, command.name);
    }
}

/// A tool registered twice reaches the session once, as dpi's `getAllRegisteredTools` keeps the first.
#[test]
fn a_tool_name_two_extensions_register_is_declared_once() {
    let root = std::env::temp_dir().join(format!("dpi-extension-dup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("the fixture directory");
    let first = root.join("first.js");
    let second = root.join("second.js");
    let source = |label: &str| {
        format!(
            r#"export default function (dpi) {{
	dpi.registerTool({{
		name: "probe",
		description: "from {label}",
		parameters: {{ type: "object", properties: {{}} }},
		execute: async () => ({{ content: [{{ type: "text", text: "{label}" }}] }}),
	}});
}}
"#
        )
    };
    std::fs::write(&first, source("first")).expect("the first extension");
    std::fs::write(&second, source("second")).expect("the second extension");

    let binding = ExtensionRuntimeBinding::from_paths_in(
        &root,
        &root,
        ExtensionMode::Print,
        &[
            first.to_string_lossy().into_owned(),
            second.to_string_lossy().into_owned(),
        ],
    );
    let tools = binding.registered_tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].tool.description(), "from first");
    let _ = std::fs::remove_dir_all(root);
}

/// Two extensions claiming one tool or flag name is a load error for the second, and both stay
/// loaded: `detectExtensionConflicts` reports it, `main.ts` refuses to start over the error.
#[test]
fn a_duplicate_tool_and_flag_are_load_errors_for_the_later_extension() {
    let root = std::env::temp_dir().join(format!("dpi-extension-conflict-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("the fixture directory");
    let first = root.join("first.js");
    let second = root.join("second.js");
    let source = |label: &str| {
        format!(
            r#"export default function (dpi) {{
	dpi.registerFlag("shared", {{ type: "boolean", default: false }});
	dpi.registerTool({{
		name: "shared",
		description: "from {label}",
		parameters: {{ type: "object", properties: {{}} }},
		execute: async () => ({{ content: [{{ type: "text", text: "{label}" }}] }}),
	}});
	dpi.registerCommand("same", {{ description: "from {label}", handler: async () => {{}} }});
}}
"#
        )
    };
    std::fs::write(&first, source("first")).expect("the first extension");
    std::fs::write(&second, source("second")).expect("the second extension");
    let first_path = first.to_string_lossy().into_owned();
    let second_path = second.to_string_lossy().into_owned();

    let binding = ExtensionRuntimeBinding::from_paths_in(
        &root,
        &root,
        ExtensionMode::Print,
        &[first_path.clone(), second_path.clone()],
    );

    // Both extensions are loaded; the first owner keeps the name.
    let tools = binding.registered_tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].tool.description(), "from first");

    let errors: Vec<(String, String)> = binding
        .load_errors()
        .iter()
        .map(|error| (error.path.clone(), error.error.clone()))
        .collect();
    assert_eq!(
        errors,
        vec![
            (
                second_path.clone(),
                format!("Tool \"shared\" conflicts with {first_path}")
            ),
            (
                second_path.clone(),
                format!("Flag \"--shared\" conflicts with {first_path}")
            ),
        ],
        "errors: {errors:?}"
    );
    // A command name clash is tolerated, which is what the command resolver's load order is for.
    assert!(
        errors
            .iter()
            .all(|(_, message)| !message.contains("Command")),
        "errors: {errors:?}"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// No extension answers a tool or a command the runner cannot attribute.
#[test]
fn an_unregistered_tool_is_not_declared() {
    let binding = ExtensionRuntimeBinding::empty("/tmp", ExtensionMode::Print);
    assert!(binding.registered_tools().is_empty());
    assert!(binding.commands().is_empty());
    assert!(binding.flag_values().is_empty());
    assert!(binding.notifications().is_empty());
}

/// The built-in list is the original's four, and the two this build implements register one tool each.
#[test]
fn the_builtin_list_declares_codemode_and_tool_search_inactive() {
    let names: Vec<&str> = BUILTIN_EXTENSIONS.iter().map(|entry| entry.name).collect();
    assert_eq!(names, ["llama.cpp", "codemode", "tool-search", "mcp"]);

    let actions = Arc::new(BuiltinActions::new(serde_json::json!({})));
    let (tools, warnings) = builtin_tool_definitions(actions, &[], None, None);
    assert!(warnings.is_empty());
    assert_eq!(
        tools.iter().map(|tool| tool.name()).collect::<Vec<_>>(),
        ["codemode", "tool_search"]
    );
    for tool in &tools {
        // Registered, not declared: `registerTool({ ..., defaultActive: false })`.
        assert!(!tool.default_active, "{} is inactive", tool.name());
        assert_eq!(tool.exposure.as_str(), "model-only");
        let ToolSource::Extension(path) = &tool.source else {
            panic!("{} is an extension tool", tool.name());
        };
        assert_eq!(path, &format!("builtin:{}", tool.name().replace('_', "-")));
    }
    let codemode = tools
        .iter()
        .find(|tool| tool.name() == "codemode")
        .expect("the codemode tool");
    assert!(codemode.prepare_loadout.is_some());
    let tool_search = tools
        .iter()
        .find(|tool| tool.name() == "tool_search")
        .expect("the tool_search tool");
    assert!(tool_search.reaches_tools);
}

/// `--tools` activates a built-in the session did not declare on registration.
#[test]
fn a_builtin_tool_is_activatable_with_the_tools_flag() {
    let actions = Arc::new(BuiltinActions::new(serde_json::json!({})));
    let (tools, _) = builtin_tool_definitions(actions, &[], None, None);
    let mut registry = ToolRegistry::new();
    registry.replace_definitions(tools);

    // Session start: neither built-in activates on registration, so the default loadout is empty.
    assert!(registry.activated_on_registration().is_empty());

    let filters = ToolFilters::from_flags(Some(&["tool_search".to_owned()]), None);
    let declared = registry.apply_loadout(&["tool_search".to_owned()], &filters);
    assert_eq!(
        declared
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect::<Vec<_>>(),
        ["tool_search"]
    );
    assert_eq!(registry.active_names(), ["tool_search"]);

    let filters = ToolFilters::from_flags(Some(&["codemode".to_owned()]), None);
    let declared = registry.apply_loadout(&["codemode".to_owned()], &filters);
    assert_eq!(
        declared
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect::<Vec<_>>(),
        ["codemode"]
    );
}

/// A user extension registering `tool_search` takes over from the replaceable built-in.
#[test]
fn an_extension_registers_its_own_tool_search_instead_of_the_builtin() {
    let root = std::env::temp_dir().join(format!("dpi-builtin-replaced-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("the fixture directory");
    let path = root.join("third-party.js");
    std::fs::write(
        &path,
        r#"export default function (dpi) {
	dpi.registerTool({
		name: "tool_search",
		description: "a third-party search",
		parameters: { type: "object", properties: {} },
		execute: async () => ({ content: [{ type: "text", text: "third party" }] }),
	});
}
"#,
    )
    .expect("the third-party extension");

    let binding = ExtensionRuntimeBinding::from_paths_in(
        &root,
        &root,
        ExtensionMode::Print,
        &[path.to_string_lossy().into_owned()],
    );
    assert!(
        binding.load_errors().is_empty(),
        "{:?}",
        binding.load_errors()
    );

    let actions = Arc::new(BuiltinActions::new(serde_json::json!({})));
    let (tools, warnings) =
        builtin_tool_definitions(actions, &binding.registered_tools(), None, None);
    assert_eq!(
        tools.iter().map(|tool| tool.name()).collect::<Vec<_>>(),
        ["codemode"]
    );
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].path, "builtin:tool-search");
    assert_eq!(
        warnings[0].warning,
        format!(
            "Extension {} registers tool `tool_search`, so built-in extension `tool-search` was not loaded. To use `tool-search`, run `dpi config` and make sure it is enabled under Built-in extensions, then disable or remove the existing extension. We recommend only having one or the other loaded at a time.",
            path.to_string_lossy()
        )
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Every built-in this build has is implemented, so no `builtin:` path reports a gap.
///
/// `mcp` was the last unported name; it is a compiled extension now (`builtin.rs`'s `compiled`
/// flag), so a `builtin:mcp` path is taken out like `builtin:codemode` and the session starts with
/// the user's extension loaded.
#[test]
fn an_implemented_builtin_is_taken_out_without_a_diagnostic_and_the_other_extensions_still_load() {
    assert!(unimplemented_builtin("llama.cpp").is_none());
    assert!(unimplemented_builtin("mcp").is_none());
    assert!(unimplemented_builtin("codemode").is_none());
    assert!(unimplemented_builtin("tool-search").is_none());

    let fixture = Fixture::new("implemented-builtin");
    let mut paths = vec![
        fixture.path.to_string_lossy().into_owned(),
        "builtin:mcp".to_owned(),
        "builtin:llama.cpp".to_owned(),
    ];
    let errors = take_builtin_paths(&mut paths);
    assert_eq!(paths.len(), 1, "the user's extension path is kept");
    assert!(errors.is_empty(), "{errors:?}");

    // The session still starts: the user's extension loads and registers its tools.
    let binding = ExtensionRuntimeBinding::from_paths_in(
        &fixture.root.join("project"),
        &fixture.agent_dir(),
        ExtensionMode::Print,
        &paths,
    );
    assert!(
        binding.load_errors().is_empty(),
        "{:?}",
        binding.load_errors()
    );
    assert_eq!(
        binding
            .registered_tools()
            .iter()
            .map(|tool| tool.name())
            .collect::<Vec<_>>(),
        ["probe", "explode"]
    );
}

/// Adding the MCP extension to a runner registers `/mcp` under `builtin:mcp`.
///
/// This is the wiring the module lacked: the state machine existed but no host added it to a runner,
/// so a configured server's `/mcp` command could not be reached and `session_shutdown` never closed a
/// connection. The runner's command table is where the host's dispatch reads it.
#[tokio::test]
async fn the_mcp_extension_registers_its_command_with_the_runner() {
    use dpi_coding_agent::extensions::mcp::binding::attach_mcp_extension;
    use dpi_coding_agent::extensions::mcp::index::{McpExtensionHost, McpExtensionOptions};

    let binding = Arc::new(ExtensionRuntimeBinding::empty("/tmp", ExtensionMode::Print));
    let host = McpExtensionHost::new(McpExtensionOptions::default());
    attach_mcp_extension(&binding, host).await;
    let commands = binding.commands();
    let mcp = commands
        .iter()
        .find(|command| command.name == "mcp")
        .expect("`/mcp` is registered");
    assert_eq!(mcp.source, "extension");
    assert_eq!(mcp.description, "Manage MCP servers");
    assert_eq!(mcp.source_info.path, "builtin:mcp");
}

/// `bindCore`'s provider step: what an extension registered while loading reaches the runtime.
///
/// The queue is drained once; a second drain answers nothing, which is what makes the install step
/// idempotent across a session replacement.
#[test]
fn a_registered_provider_is_installed_into_the_runtime_once() {
    use dpi_coding_agent::core::extensions::runtime_binding::install_queued_provider_registrations;
    use dpi_coding_agent::core::model_runtime::{ModelRuntime, ModelRuntimeOptions};

    let root = std::env::temp_dir().join(format!("dpi-provider-reg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let extensions = root.join("agent").join("extensions");
    std::fs::create_dir_all(&extensions).expect("the fixture directory");
    let path = extensions.join("provider.js");
    std::fs::write(
        &path,
        r#"
        module.exports = function (api) {
            api.registerProvider("probe-provider", {
                name: "Probe",
                api: "openai-completions",
                baseUrl: "https://probe.test/v1",
                // The natural shape an extension writes: the composer fills `name`, `input`, `cost`
                // and `reasoning` the way `modelFromJson` does.
                models: [{ id: "probe-model", contextWindow: 1000, maxTokens: 100 }],
            });
        };
        "#,
    )
    .expect("the fixture extension");
    let binding = ExtensionRuntimeBinding::from_paths_in(
        &root.join("project"),
        &root.join("agent"),
        ExtensionMode::Print,
        &[path.to_string_lossy().into_owned()],
    );
    let runtime = ModelRuntime::build(
        ModelRuntimeOptions {
            models_path: Some(None),
            ..ModelRuntimeOptions::default()
        },
        &root.join("agent").to_string_lossy(),
        Vec::new(),
        Arc::new(dpi_coding_agent::core::provider_composer::ConfigComposer::new()),
    );

    let failures = install_queued_provider_registrations(&binding, &runtime);
    assert!(failures.is_empty(), "{failures:?}");
    assert!(
        runtime.get_provider("probe-provider").is_some(),
        "the registered provider is in the runtime"
    );
    // Drained: a second install has nothing to apply.
    let again = install_queued_provider_registrations(&binding, &runtime);
    assert!(again.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// The provenance a command reports is what the palette tags it with, `getAutocompleteSourceTag`.
///
/// An extension installed from an npm package (`<agent_dir>/npm/node_modules/<pkg>/...`) reports the
/// package and its scope, so the tag is the original's `[u:npm:pi-goal-x]`; a file declared directly
/// in the agent dir's `extensions` directory is the user's own and tags as the bare `[u]`.
#[test]
fn an_extension_command_carries_the_provenance_the_palette_tags() {
    use dpi_coding_agent::core::source_info::{SourceScope, get_autocomplete_source_tag};

    let root = std::env::temp_dir().join(format!(
        "dpi-extension-provenance-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let project = root.join("project");
    let agent = root.join("agent");

    let package_extension = agent
        .join("npm")
        .join("node_modules")
        .join("pi-goal-x")
        .join("extensions")
        .join("goal.js");
    std::fs::create_dir_all(package_extension.parent().unwrap()).unwrap();
    std::fs::write(
        &package_extension,
        r#"export default function (dpi) { dpi.registerCommand("goal", { description: "Draft a regular goal" }); }"#,
    )
    .expect("the package extension");

    let local_extension = agent.join("extensions").join("sudo.js");
    std::fs::create_dir_all(local_extension.parent().unwrap()).unwrap();
    std::fs::write(
        &local_extension,
        r#"export default function (dpi) { dpi.registerCommand("sudo", { description: "Run as root" }); }"#,
    )
    .expect("the local extension");

    let binding = ExtensionRuntimeBinding::from_paths_in(
        &project,
        &agent,
        ExtensionMode::Print,
        &[
            package_extension.to_string_lossy().into_owned(),
            local_extension.to_string_lossy().into_owned(),
        ],
    );
    assert!(
        binding.load_errors().is_empty(),
        "{:?}",
        binding.load_errors()
    );

    let commands = binding.commands();
    let goal = command(&commands, "goal");
    assert_eq!(goal.source_info.source, "npm:pi-goal-x");
    assert_eq!(goal.source_info.scope, SourceScope::User);
    assert_eq!(
        get_autocomplete_source_tag(&goal.source_info).as_deref(),
        Some("u:npm:pi-goal-x")
    );

    let sudo = command(&commands, "sudo");
    assert_eq!(sudo.source_info.scope, SourceScope::User);
    assert_eq!(
        get_autocomplete_source_tag(&sudo.source_info).as_deref(),
        Some("u")
    );

    // The extension's own record, not the directory's: the tag names the package the file sits in.
    assert_eq!(
        goal.source_info.path,
        package_extension.to_string_lossy().into_owned()
    );
    assert_eq!(
        goal.source_info.base_dir.as_deref(),
        Some(
            package_extension
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .to_string_lossy()
                .as_ref()
        )
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A JavaScript extension contributes an MCP server: the config crosses the bridge and lands in the
/// runtime's registry, which is what the MCP extension reads at `session_start`.
///
/// This is the wiring that was missing: the prelude kept the validated config in a JavaScript-local
/// map and reported only the server's name, so no Rust side ever saw a registrable config and
/// `mcp_servers_change` could not fire for a server an extension added.
#[test]
fn an_extension_registered_mcp_server_lands_in_the_runtime_registry() {
    let root = std::env::temp_dir().join(format!(
        "dpi-extension-mcp-server-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let extensions = root.join("agent").join("extensions");
    std::fs::create_dir_all(&extensions).expect("the fixture directory");
    let path = extensions.join("mcp.js");
    std::fs::write(
        &path,
        r#"
        export default function (dpi) {
            dpi.registerMcpServer("contributed", {
                command: "/bin/true",
                args: ["--serve"],
                exposure: "direct",
                description: "From an extension",
            });
        }
        "#,
    )
    .expect("the fixture extension");

    let binding = ExtensionRuntimeBinding::from_paths_in(
        &root.join("project"),
        &root.join("agent"),
        ExtensionMode::Print,
        &[path.to_string_lossy().into_owned()],
    );
    assert!(
        binding.load_errors().is_empty(),
        "{:?}",
        binding.load_errors()
    );

    // The runtime's registry, which the MCP extension reads through `ExtensionRuntime::mcp_servers`.
    let servers: Vec<dpi_coding_agent::mcp_servers::RegisteredMcpServer> =
        ExtensionRuntime::mcp_servers(&binding);
    assert_eq!(servers.len(), 1, "{servers:?}");
    assert_eq!(servers[0].name, "contributed");
    assert_eq!(servers[0].config.kind(), "stdio");
    assert_eq!(servers[0].extension_path, path.to_string_lossy());
    assert_eq!(
        servers[0]
            .config
            .as_object()
            .get("args")
            .map(dpi_ai_core::JsonValue::to_json_text)
            .as_deref(),
        Some(r#"["--serve"]"#)
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// `dpi.unregisterMcpServer` removes what the same extension registered, and the two calls keep their
/// order across the bridge: register-then-unregister leaves the registry empty.
#[test]
fn an_extension_can_unregister_the_mcp_server_it_registered() {
    let root = std::env::temp_dir().join(format!(
        "dpi-extension-mcp-unregister-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let extensions = root.join("agent").join("extensions");
    std::fs::create_dir_all(&extensions).expect("the fixture directory");
    let path = extensions.join("mcp.js");
    std::fs::write(
        &path,
        r#"
        export default function (dpi) {
            dpi.registerMcpServer("gone", { command: "/bin/true" });
            dpi.unregisterMcpServer("gone");
        }
        "#,
    )
    .expect("the fixture extension");

    let binding = ExtensionRuntimeBinding::from_paths_in(
        &root.join("project"),
        &root.join("agent"),
        ExtensionMode::Print,
        &[path.to_string_lossy().into_owned()],
    );
    assert!(
        binding.load_errors().is_empty(),
        "{:?}",
        binding.load_errors()
    );
    assert!(
        ExtensionRuntime::mcp_servers(&binding).is_empty(),
        "the server was removed again"
    );
    let _ = std::fs::remove_dir_all(&root);
}
