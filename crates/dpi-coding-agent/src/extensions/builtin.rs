// The built-in extensions: the four the CLI always has, and the four this build implements.
//
// `extensions/index.ts` declares four inline extensions and `main.ts:613` prepends them to the
// factories a caller supplies, so they load before any user extension and a `builtin:<name>` path
// names one. All four are ported: `codemode` and `tool-search` register a tool, `llama.cpp` is a
// compiled extension with its provider and `/llama` command, and `mcp` is a compiled extension the
// host starts over the session - it registers one tool per configured server rather than a single
// tool of its own, so it has no [`BuiltinFactory`].
//
// ## What an entry is here
//
// The original's entry is `{ name, factory, builtin: true, replaceable?: true }`, where the factory is
// a JavaScript function receiving `dpi` and registering a tool. This crate's built-ins are Rust, and
// `create_codemode_extension`/`create_tool_search_extension` already return the tool such a factory
// would have registered, so an entry holds that factory as a function pointer and
// [`builtin_tool_definitions`] builds the tool. Both tools are registered `defaultActive: false`, so
// they exist from session start and the model only sees one after `--tools`, `defaultTools` or
// `setActiveTools()` activates it.
//
// ## Replacement
//
// `replaceable` is the original's rule: the CLI loads a built-in before any user extension, so a
// built-in that registered a name another extension also registers would win by order. Instead the
// replaceable one yields, and the warning names the extension that took the name - the text
// `omitReplacedExtensions` writes. The decision is made on tool names only, which is what these two
// built-ins register; neither declares a command or a flag.
//
// ## What the built-in tools read
//
// `create_codemode_extension` and `create_tool_search_extension` take the session as
// `Arc<dyn ExtensionActions>` (`dpi` upstream). [`BuiltinActions`] is that handle: the tool registry and
// the session name answer from the live session, the settings document is the one the host read at
// session start, and the members with no session method yet are the extension API's documented gap.

use std::sync::{Arc, Mutex, Weak};

use dpi_ai_core::{JsonValue, Model, ThinkingLevel};

use crate::core::agent_session::SessionCore;
use crate::core::agent_session::config::ModelMutationOptions;
use crate::core::agent_session::tools::{
    ToolDefinition as SessionToolDefinition, ToolLoadout as SessionToolLoadout,
    ToolLoadoutChanges as SessionToolLoadoutChanges, ToolSource,
};
use crate::core::extensions::types::{
    ExtensionActions, ExtensionLoadError, ExtensionLoadWarning, LoadedExtension, OutgoingMessage,
    SendMessageOptions, SendUserMessageOptions,
};
use crate::core::slash_commands::SlashCommandInfo;
use crate::core::source_info::{
    BUILTIN_PATH_PREFIX, SyntheticSourceInfoOptions, create_synthetic_source_info,
};
use crate::core::tools::tool_definition_wrapper::ExecutableTool;
use crate::extensions::codemode::index::{CodemodeExtensionOptions, create_codemode_extension};
use crate::extensions::codemode::tool::CodemodeModelRuntime;
use crate::extensions::tool_definition::{
    PrepareLoadoutFn, ToolLoadout as ExtensionToolLoadout, ToolNamespace,
};
use crate::extensions::tool_search::index::create_tool_search_extension;
use crate::messages::MessageContent;
use crate::settings_manager::Settings;

/// Builds one built-in extension's tool, `(dpi) => dpi.registerTool(...)`.
///
/// The factory resolves any package asset it points at itself, through the helpers in
/// [`crate::config`], because each built-in's document is its own.
///
/// The model registry is the session's `ctx.modelRegistry` equivalent: `codemode` exposes it to scripts
/// as `models.*`, and the other factories ignore it. A host without one passes `None`, and codemode
/// then declares the namespace without registering a global.
pub type BuiltinFactory =
    fn(Arc<dyn ExtensionActions>, Option<&CodemodeModelRuntime>) -> ExecutableTool;

/// One entry of `builtInExtensions`.
#[derive(Clone, Copy)]
pub struct BuiltinExtension {
    /// The name a `builtin:<name>` path resolves against.
    pub name: &'static str,
    /// Whether another extension registering one of its names replaces it.
    pub replaceable: bool,
    /// Whether it supplies the code of a `builtin:<name>` resource instead of loading inline. True for
    /// every member, which is what the original's list states.
    pub builtin: bool,
    /// The tool it registers, or `None` for a built-in whose registration the host drives itself.
    pub factory: Option<BuiltinFactory>,
    /// Whether the host starts it as a compiled extension rather than through a [`BuiltinFactory`].
    ///
    /// `llama.cpp` registers a provider and a command, and `mcp` registers one tool per configured
    /// server on a live session; neither is a single tool this list could build before a session
    /// exists, so the hosts construct them after it does.
    pub compiled: bool,
}

/// `builtInExtensions`, in load order.
///
/// The order is the original's and it is what the startup list and the load order follow:
/// `llama.cpp`, `codemode`, `tool-search`, `mcp`.
pub const BUILTIN_EXTENSIONS: [BuiltinExtension; 4] = [
    BuiltinExtension {
        name: "llama.cpp",
        replaceable: false,
        builtin: true,
        factory: None,
        compiled: true,
    },
    BuiltinExtension {
        name: "codemode",
        replaceable: true,
        builtin: true,
        factory: Some(codemode_tool),
        compiled: false,
    },
    BuiltinExtension {
        name: "tool-search",
        replaceable: true,
        builtin: true,
        factory: Some(tool_search_tool),
        compiled: false,
    },
    BuiltinExtension {
        name: "mcp",
        replaceable: true,
        builtin: true,
        factory: None,
        compiled: true,
    },
];

/// The entry `builtin:<name>` names.
#[must_use]
pub fn builtin_extension(name: &str) -> Option<&'static BuiltinExtension> {
    BUILTIN_EXTENSIONS.iter().find(|entry| entry.name == name)
}

/// The diagnostic a `builtin:<name>` path reports when this build does not implement that built-in.
///
/// `None` for a name this build implements and for a name that is not a built-in at all: the second
/// case keeps the binding's `Unknown built-in extension: <path>`, which is the original's text for a
/// name no list entry has.
///
/// A member either builds a tool ([`BuiltinExtension::factory`]) or is a compiled extension the host
/// starts itself ([`BuiltinExtension::compiled`]); only a name with neither is unimplemented, which no
/// entry is today.
#[must_use]
pub fn unimplemented_builtin(name: &str) -> Option<String> {
    let entry = builtin_extension(name)?;
    (entry.factory.is_none() && !entry.compiled).then(|| unported_message(name))
}

/// What a `builtin:<name>` path reports when this build does not implement it.
fn unported_message(name: &str) -> String {
    format!("Built-in extension \"{name}\" is not ported yet and was not loaded.")
}

/// Removes the `builtin:` paths the host loads itself, and reports the ones it cannot.
///
/// A host that prepends [`builtin_tool_definitions`] has already loaded every built-in this build
/// implements, so leaving `builtin:codemode` in the extension paths would make the binding refuse it
/// as unknown. A path for an unimplemented built-in is removed too, with the diagnostic naming it; a
/// `builtin:` path no list entry has stays, so the binding answers the original's
/// `Unknown built-in extension: <path>`.
pub fn take_builtin_paths(paths: &mut Vec<String>) -> Vec<ExtensionLoadError> {
    let mut errors = Vec::new();
    paths.retain(|path| {
        let entry = path
            .strip_prefix(BUILTIN_PATH_PREFIX)
            .and_then(builtin_extension);
        let Some(entry) = entry else {
            return true;
        };
        if entry.name != "llama.cpp" && entry.factory.is_none() && !entry.compiled {
            errors.push(ExtensionLoadError {
                path: path.clone(),
                error: unported_message(entry.name),
            });
        }
        false
    });
    errors
}

/// The tools the built-in extensions declare, minus the ones a loaded extension replaced.
///
/// `registered` is every tool the user's extensions registered, in load order, which is what
/// `getAllRegisteredTools()` answers. Each built-in tool becomes a session definition carrying the
/// extension's `promptSnippet`, guidelines, exposure and `prepareLoadout`, with
/// `ToolSource::Extension("builtin:<name>")` - the original registers them through `pi.registerTool`,
/// so they are extension tools, not built-in tools.
#[must_use]
pub fn builtin_tool_definitions(
    actions: Arc<dyn ExtensionActions>,
    registered: &[SessionToolDefinition],
    context_factory: Option<&crate::core::tools::tool_definition_wrapper::ToolContextFactory>,
    models: Option<&CodemodeModelRuntime>,
) -> (Vec<SessionToolDefinition>, Vec<ExtensionLoadWarning>) {
    let mut records: Vec<LoadedExtension> = registered
        .iter()
        .filter_map(|tool| {
            let ToolSource::Extension(owner) = &tool.source else {
                return None;
            };
            Some(extension_record(owner, &[tool.name()], false))
        })
        .collect();
    let builtins: Vec<(&'static BuiltinExtension, String, ExecutableTool)> = BUILTIN_EXTENSIONS
        .iter()
        .filter_map(|entry| {
            let factory = entry.factory?;
            let tool = factory(Arc::clone(&actions), models);
            let path = format!("{BUILTIN_PATH_PREFIX}{}", entry.name);
            Some((entry, path, tool))
        })
        .collect();
    for (entry, path, tool) in &builtins {
        records.push(extension_record(
            path,
            &[&tool.definition.name],
            entry.replaceable,
        ));
    }

    let mut warnings = Vec::new();
    let kept = crate::core::resource_loader::omit_replaced_extensions(records, &mut warnings);
    let definitions = builtins
        .into_iter()
        .filter(|(_, path, _)| kept.iter().any(|record| &record.path == path))
        .map(|(_, path, tool)| {
            // The session's context, so `codemode`'s nested calls and `tool_search` run against it the
            // way the original's `wrapRegisteredTools(tools, runner)` does.
            let tool = match context_factory {
                Some(factory) => tool.with_context_factory(Arc::clone(factory)),
                None => tool,
            };
            session_definition(tool, &path)
        })
        .collect();
    (definitions, warnings)
}

/// The `codemode` tool, `createCodemodeExtension()`.
///
/// Its description points a script's author at the package's `docs/codemode.md`, which is the file
/// `codemode_docs_path` resolves - the tool takes the document, not the directory.
fn codemode_tool(
    actions: Arc<dyn ExtensionActions>,
    models: Option<&CodemodeModelRuntime>,
) -> ExecutableTool {
    let docs_path =
        crate::extensions::codemode::tool::codemode_docs_path(&crate::config::get_package_dir(""));
    create_codemode_extension(
        &CodemodeExtensionOptions {
            model_runtime: models.cloned(),
            ..CodemodeExtensionOptions::default()
        },
        actions,
        &docs_path,
    )
}

/// The `tool_search` tool, `createToolSearchExtension()`.
fn tool_search_tool(
    actions: Arc<dyn ExtensionActions>,
    _models: Option<&CodemodeModelRuntime>,
) -> ExecutableTool {
    create_tool_search_extension(actions)
}

/// A load record for one extension and the tool names it claims, which is what
/// `omitReplacedExtensions` reads.
fn extension_record(path: &str, tools: &[&str], replaceable: bool) -> LoadedExtension {
    let mut record = LoadedExtension::new(
        path,
        path,
        create_synthetic_source_info(path, &SyntheticSourceInfoOptions::new("builtin")),
    );
    record.hidden = path.starts_with(BUILTIN_PATH_PREFIX);
    record.replaceable = replaceable;
    record.tools = tools.iter().map(|tool| (*tool).to_owned()).collect();
    record
}

/// A built-in tool as the session's registry holds it.
///
/// The registry's definition names the same members as the tool author's, but the two views of the
/// loadout differ: the author's hook receives the [`ExtensionToolLoadout`] trait, the registry passes
/// its own struct, so the hook is adapted rather than copied.
fn session_definition(tool: ExecutableTool, path: &str) -> SessionToolDefinition {
    let definition = tool.definition.clone();
    SessionToolDefinition {
        tool: tool.into_agent_tool(),
        exposure: session_exposure(definition.exposure),
        namespace: definition.namespace.as_ref().map(|name| name.name.clone()),
        prompt_snippet: definition.prompt_snippet.clone(),
        prompt_guidelines: definition.prompt_guidelines.clone(),
        default_active: definition.activates_on_registration(),
        reaches_tools: definition.reaches_tools.is_some(),
        constrained_sampling: definition.constrained_sampling.clone(),
        prepare_loadout: definition.prepare_loadout.clone().map(loadout_adapter),
        source: ToolSource::Extension(path.to_owned()),
    }
}

/// Adapts a tool's `prepareLoadout` to the registry's loadout view.
fn loadout_adapter(
    hook: PrepareLoadoutFn,
) -> Arc<dyn Fn(&SessionToolLoadout<'_>) -> SessionToolLoadoutChanges + Send + Sync> {
    Arc::new(move |loadout: &SessionToolLoadout<'_>| {
        let snapshot = LoadoutSnapshot::of(loadout);
        hook(&snapshot)
            .map(|changes| SessionToolLoadoutChanges {
                descriptions: changes.descriptions,
                hidden_declarations: changes.hidden_declarations,
            })
            .unwrap_or_default()
    })
}

/// The registry's [`SessionToolLoadout`] seen as the [`ExtensionToolLoadout`] a hook declares.
///
/// A snapshot, not a borrow. The hook's trait requires `Send + Sync` and the registry's lookup
/// closures are neither, so the answers are copied into three maps for the names the hook can ask
/// about - the declared, callable and registered ones, which is every name it sees. The cost is three
/// maps per request while a built-in `prepareLoadout` tool is active; the registry already builds the
/// three name lists for the same call.
struct LoadoutSnapshot {
    declared: Vec<Arc<dyn dpi_agent::AgentTool>>,
    callable: Vec<Arc<dyn dpi_agent::AgentTool>>,
    registered: Vec<Arc<dyn dpi_agent::AgentTool>>,
    exposure: std::collections::BTreeMap<String, crate::extensions::tool_definition::ToolExposure>,
    namespace: std::collections::BTreeMap<String, ToolNamespace>,
    guidelines: std::collections::BTreeMap<String, Vec<String>>,
}

impl LoadoutSnapshot {
    fn of(loadout: &SessionToolLoadout<'_>) -> Self {
        let declared = loadout.declared.to_vec();
        let callable = loadout.callable.to_vec();
        let registered = loadout.registered.to_vec();
        let names: std::collections::BTreeSet<String> = declared
            .iter()
            .chain(callable.iter())
            .chain(registered.iter())
            .map(|tool| tool.name().to_owned())
            .collect();
        let mut exposure = std::collections::BTreeMap::new();
        let mut namespace = std::collections::BTreeMap::new();
        let mut guidelines = std::collections::BTreeMap::new();
        for name in names {
            exposure.insert(name.clone(), extension_exposure((loadout.exposure)(&name)));
            if let Some(namespace_name) = (loadout.namespace)(&name) {
                namespace.insert(
                    name.clone(),
                    ToolNamespace {
                        name: namespace_name,
                        ..ToolNamespace::default()
                    },
                );
            }
            guidelines.insert(name.clone(), (loadout.prompt_guidelines)(&name));
        }
        Self {
            declared,
            callable,
            registered,
            exposure,
            namespace,
            guidelines,
        }
    }
}

impl ExtensionToolLoadout for LoadoutSnapshot {
    fn declared(&self) -> Vec<Arc<dyn dpi_agent::AgentTool>> {
        self.declared.clone()
    }

    fn callable(&self) -> Vec<Arc<dyn dpi_agent::AgentTool>> {
        self.callable.clone()
    }

    fn registered(&self) -> Vec<Arc<dyn dpi_agent::AgentTool>> {
        self.registered.clone()
    }

    fn exposure(&self, name: &str) -> crate::extensions::tool_definition::ToolExposure {
        self.exposure
            .get(name)
            .copied()
            .unwrap_or(crate::extensions::tool_definition::ToolExposure::Hidden)
    }

    fn namespace(&self, name: &str) -> Option<ToolNamespace> {
        self.namespace.get(name).cloned()
    }

    fn prompt_guidelines(&self, name: &str) -> Vec<String> {
        self.guidelines.get(name).cloned().unwrap_or_default()
    }
}

/// The registry's exposure as the tool author's, `ToolExposure`'s two spellings of one union.
fn extension_exposure(
    exposure: crate::core::agent_session::tools::ToolExposure,
) -> crate::extensions::tool_definition::ToolExposure {
    use crate::core::agent_session::tools::ToolExposure as Session;
    use crate::extensions::tool_definition::ToolExposure as Extension;
    match exposure {
        Session::Direct => Extension::Direct,
        Session::ModelOnly => Extension::ModelOnly,
        Session::Codemode => Extension::Codemode,
        Session::Deferred => Extension::Deferred,
        Session::Hidden => Extension::Hidden,
    }
}

/// The tool author's exposure as the registry's, the inverse of [`extension_exposure`].
fn session_exposure(
    exposure: crate::extensions::tool_definition::ToolExposure,
) -> crate::core::agent_session::tools::ToolExposure {
    use crate::core::agent_session::tools::ToolExposure as Session;
    use crate::extensions::tool_definition::ToolExposure as Extension;
    match exposure {
        Extension::Direct => Session::Direct,
        Extension::ModelOnly => Session::ModelOnly,
        Extension::Codemode => Session::Codemode,
        Extension::Deferred => Session::Deferred,
        Extension::Hidden => Session::Hidden,
    }
}

/// The session answers a built-in tool reads, `pi` in the original's factory.
///
/// The host binds the session once it exists ([`BuiltinActions::bind`]); the tools are only declared
/// before that, so a call cannot arrive unbound.
pub struct BuiltinActions {
    /// The live session. A `Weak` because the session owns the tools, so a strong handle here would
    /// keep the session alive from inside its own tool table.
    session: Mutex<Option<Weak<SessionCore>>>,
    /// The merged settings document the host read at session start.
    settings: Settings,
}

impl BuiltinActions {
    /// A handle for `settings`, not yet bound to a session.
    #[must_use]
    pub fn new(settings: Settings) -> Self {
        Self {
            session: Mutex::new(None),
            settings,
        }
    }

    /// Points the handle at the session the built-in tools run in.
    pub fn bind(&self, session: &Arc<SessionCore>) {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(session));
    }

    /// The bound session, when there is one.
    fn session(&self) -> Option<Arc<SessionCore>> {
        self.session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(Weak::upgrade)
    }
}

impl std::fmt::Debug for BuiltinActions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BuiltinActions")
            .field("bound", &self.session().is_some())
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl ExtensionActions for BuiltinActions {
    // The four delivery members and the label have no session method yet; a tool that sends a
    // message, appends an entry or labels one does nothing rather than pretending it did
    // (`docs/REMAINING.md` 3.3/3.4).
    fn send_message(&self, _message: OutgoingMessage, _options: SendMessageOptions) {}

    fn send_user_message(&self, _content: MessageContent, _options: SendUserMessageOptions) {}

    fn append_entry(&self, _custom_type: &str, _data: Option<JsonValue>) {}

    fn set_session_name(&self, name: &str) {
        if let Some(session) = self.session() {
            session.set_session_name(name);
        }
    }

    fn get_session_name(&self) -> Option<String> {
        self.session().and_then(|session| session.session_name())
    }

    fn set_label(&self, _entry_id: &str, _label: Option<&str>) {}

    fn get_active_tools(&self) -> Vec<String> {
        self.session()
            .map(|session| session.active_tool_names())
            .unwrap_or_default()
    }

    fn get_all_tools(&self) -> Vec<crate::core::agent_session::tools::ToolInfo> {
        self.session()
            .map(|session| session.all_tools())
            .unwrap_or_default()
    }

    fn get_settings(&self) -> Settings {
        self.settings.clone()
    }

    fn set_active_tools(&self, tool_names: &[String]) {
        if let Some(session) = self.session() {
            session.set_active_tools_by_name(tool_names);
        }
    }

    // The registry is rebuilt when a tool registers; nothing here registers one.
    fn refresh_tools(&self) {}

    // Slash commands are the session's, and the session does not expose their list yet.
    fn get_commands(&self) -> Vec<SlashCommandInfo> {
        Vec::new()
    }

    async fn set_model(&self, model: &Model) -> Result<bool, String> {
        let Some(session) = self.session() else {
            return Err("the built-in tools are not bound to a session".to_owned());
        };
        session
            .set_model(model.clone(), ModelMutationOptions::default())
            .await
            .map(|()| true)
            .map_err(|error| error.to_string())
    }

    fn get_thinking_level(&self) -> ThinkingLevel {
        // `ThinkingLevel` upstream has no `off` (`ModelThinkingLevel` is the one that does), so a
        // session with reasoning off reports the lowest level rather than inventing a variant.
        self.session()
            .and_then(|session| thinking_level_of(session.thinking_level()))
            .unwrap_or(ThinkingLevel::Minimal)
    }

    fn set_thinking_level(&self, level: ThinkingLevel) {
        if let Some(session) = self.session() {
            session
                .set_thinking_level(model_thinking_level(level), ModelMutationOptions::default());
        }
    }
}

/// A session level as a requestable one: `off` has no `ThinkingLevel` and reads as absent.
fn thinking_level_of(level: dpi_ai_core::ModelThinkingLevel) -> Option<ThinkingLevel> {
    crate::core::sdk::thinking_level_of(level)
}

/// A requestable level as a session one.
fn model_thinking_level(level: ThinkingLevel) -> dpi_ai_core::ModelThinkingLevel {
    match level {
        ThinkingLevel::Minimal => dpi_ai_core::ModelThinkingLevel::Minimal,
        ThinkingLevel::Low => dpi_ai_core::ModelThinkingLevel::Low,
        ThinkingLevel::Medium => dpi_ai_core::ModelThinkingLevel::Medium,
        ThinkingLevel::High => dpi_ai_core::ModelThinkingLevel::High,
        ThinkingLevel::Xhigh => dpi_ai_core::ModelThinkingLevel::Xhigh,
        ThinkingLevel::Max => dpi_ai_core::ModelThinkingLevel::Max,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_the_originals_four_in_order() {
        let names: Vec<&str> = BUILTIN_EXTENSIONS.iter().map(|entry| entry.name).collect();
        assert_eq!(names, ["llama.cpp", "codemode", "tool-search", "mcp"]);
        assert!(BUILTIN_EXTENSIONS.iter().all(|entry| entry.builtin));
        assert!(
            BUILTIN_EXTENSIONS
                .iter()
                .filter(|entry| entry.replaceable)
                .map(|entry| entry.name)
                .eq(["codemode", "tool-search", "mcp"])
        );
    }

    #[test]
    fn every_builtin_name_this_build_has_reports_nothing() {
        assert_eq!(unimplemented_builtin("mcp"), None);
        assert_eq!(unimplemented_builtin("llama.cpp"), None);
        assert_eq!(unimplemented_builtin("codemode"), None);
        assert_eq!(unimplemented_builtin("tool-search"), None);
        assert_eq!(unimplemented_builtin("nope"), None);
    }

    #[test]
    fn a_builtin_path_is_taken_out_and_the_unknown_name_is_left_to_the_binding() {
        let mut paths = vec![
            "/tmp/a.js".to_owned(),
            "builtin:codemode".to_owned(),
            "builtin:mcp".to_owned(),
            "builtin:nope".to_owned(),
        ];
        let errors = take_builtin_paths(&mut paths);
        // `builtin:mcp` is implemented, so it is taken out without a diagnostic: the host starts it.
        assert_eq!(paths, ["/tmp/a.js".to_owned(), "builtin:nope".to_owned()]);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn a_source_info_for_a_builtin_is_synthetic() {
        let record = extension_record("builtin:codemode", &["codemode"], true);
        assert!(record.hidden);
        assert!(record.replaceable);
        assert_eq!(record.tools, ["codemode"]);
        assert_eq!(record.source_info.source, "builtin");
        assert_eq!(record.source_info.path, "builtin:codemode");
    }

    #[test]
    fn an_unbound_handle_answers_the_empty_values() {
        let actions = BuiltinActions::new(serde_json::json!({"codemode": {"mode": "only"}}));
        assert!(actions.get_all_tools().is_empty());
        assert!(actions.get_active_tools().is_empty());
        assert!(actions.get_commands().is_empty());
        assert_eq!(actions.get_settings()["codemode"]["mode"], "only");
        assert_eq!(actions.get_thinking_level(), ThinkingLevel::Minimal);
    }
}
