// The cwd-bound services one session runs against, and the diagnostics they produce.
//
// `core/agent-session-services.ts` exists for one reason, stated in its own header: a session's cwd can
// change (`/resume`, `/import`, a fork into another repository), and everything bound to the old cwd -
// settings, the resource loader, the model runtime - has to be recreated. So service creation is one
// function and session creation is another, and the caller resolves model, thinking and tool options
// against the *new* services before constructing a session.
//
// ## The order
//
// `createAgentSessionServices` is a sequence, and the sequence is the contract because later steps read
// what earlier ones produced:
//
//   1. resolve `cwd` and `agentDir` (`agentDir` defaults to [`crate::config::get_agent_dir`]);
//   2. build or accept the [`ModelRuntime`], whose defaults are `auth.json` and `models.json` under
//      `agentDir`;
//   3. build or accept the settings manager;
//   4. build the resource loader against all three and reload it;
//   5. apply the extension provider, native-provider and virtual-model registrations the loader queued,
//      collecting one diagnostic per failure and *clearing* each queue;
//   6. refresh with no network, then report `models.json` as a **warning** rather than an error;
//   7. apply the extension flag values.
//
// Steps 5 and 6 are the ones worth stating. A failed registration is a diagnostic, not a thrown error:
// one broken extension must not make the CLI refuse to start, and its message names the extension's path
// so a user can find it. And `models.json` failing is a warning for the same reason with a different
// consequence - the runtime keeps working without the file's models, while an error would make the CLI
// exit.
//
// ## Why the resource loader is a trait
//
// `core/resource-loader.ts` is 1,327 lines: skills, prompt templates, themes, context files, packages,
// built-in extensions, trust-gated discovery and the whole `reload` pipeline. None of it is ported, and
// none of it is what this module decides - this module *calls* it and reads three answers: the extensions
// result, whether a reload succeeded, and the extension flag values. [`ResourceLoader`] is those answers.
// The alternative, a struct that answered "no extensions", would let a session compile with an extension
// system that silently does nothing, which is the failure mode this port refuses.
//
// ## Measured
//
// The two flag diagnostics - `Extension flag "--name" requires a value` and
// `Unknown option`/`Unknown options: --a, --b` - are the original's text, compared by
// `tests/coding_agent_runtime_chain.rs`.

use std::collections::BTreeMap;
use std::sync::Arc;

use dpi_ai_core::JsonValue;

use crate::core::agent_session::seams::SettingsStore;
use crate::core::model_runtime::{ModelRuntime, ModelRuntimeOptions, VirtualModelRegistration};
use crate::core::sdk::SessionTargets;
use crate::utils::paths::{PathInputOptions, resolve_path};

/// One non-fatal issue collected while creating services or a session.
///
/// The app layer decides whether a warning is shown and whether an error aborts startup, which is why this
/// carries a level rather than being an `Err`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionRuntimeDiagnostic {
    /// How serious it is.
    pub level: DiagnosticLevel,
    /// The text a user reads.
    pub message: String,
}

/// `AgentSessionRuntimeDiagnostic.type`.
///
/// `Hash` because a diagnostic's identity for de-duplication is its level and message together, and a
/// fieldless enum hashes without allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiagnosticLevel {
    /// Worth knowing, nothing is wrong.
    Info,
    /// Something is degraded; the session still works.
    Warning,
    /// Something the user asked for did not happen.
    Error,
}

impl DiagnosticLevel {
    /// The wire spelling, which the original's union member is.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            DiagnosticLevel::Info => "info",
            DiagnosticLevel::Warning => "warning",
            DiagnosticLevel::Error => "error",
        }
    }

    /// A diagnostic at this level.
    #[must_use]
    pub fn diagnostic(self, message: impl Into<String>) -> AgentSessionRuntimeDiagnostic {
        AgentSessionRuntimeDiagnostic {
            level: self,
            message: message.into(),
        }
    }
}

/// One value an extension registered as a flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionFlagType {
    /// A `boolean` flag, set to `true` when named and taking no value.
    Boolean,
    /// A `string` flag, which requires a value.
    String,
}

/// One extension's registrations, as the loader reports them.
///
/// `Extension` in the original carries handlers, tools, commands, renderers and shortcuts; this module
/// reads one member, its `flags`, because that is what `applyExtensionFlagValues` needs to decide whether a
/// `--flag=value` from the command line is valid.
#[derive(Clone, Debug, Default)]
pub struct LoadedExtension {
    /// The extension's path, which every diagnostic about it names.
    pub path: String,
    /// The flags it registered, by name.
    pub flags: BTreeMap<String, ExtensionFlagType>,
}

/// A provider registration an extension queued during loading.
#[derive(Clone, Debug)]
pub struct PendingProviderRegistration {
    /// The provider id the registration names.
    pub name: String,
    /// The registration's configuration, as the extension wrote it.
    pub config: JsonValue,
    /// The extension that queued it.
    pub extension_path: String,
}

/// A native provider an extension queued during loading.
#[derive(Clone, Debug)]
pub struct PendingNativeProviderRegistration {
    /// The provider.
    pub provider: Arc<dpi_ai::provider_registry::Provider>,
    /// The extension that queued it.
    pub extension_path: String,
}

/// A virtual model an extension queued during loading.
///
/// Not `Clone`: [`VirtualModelRegistration`] holds a boxed resolver, so a registration is drained and used
/// rather than copied.
#[derive(Debug)]
pub struct PendingVirtualModelRegistration {
    /// The registration, ready for [`ModelRuntime::register_virtual_model`].
    pub definition: VirtualModelRegistration,
    /// The extension that queued it.
    pub extension_path: String,
}

/// The queues an extension's loading fills, and the flag values it resolved.
///
/// `ExtensionRuntimeState` in the original also carries the context factory, the staleness guard and the
/// event-bus subscriptions, which are the runner's; these five members are what this module drains.
#[derive(Debug, Default)]
pub struct ExtensionRuntimeQueues {
    /// Values the command line set for registered flags, and defaults set during registration.
    ///
    /// Behind a mutex because the loader fills it during registration and this module writes after: both
    /// are `&self` on a shared object, which is the same arrangement `ExtensionRuntimeState` has.
    pub flag_values: std::sync::Mutex<BTreeMap<String, JsonValue>>,
    /// Provider registrations waiting to be applied.
    pub pending_provider_registrations: std::sync::Mutex<Vec<PendingProviderRegistration>>,
    /// Native provider registrations waiting to be applied.
    pub pending_native_provider_registrations:
        std::sync::Mutex<Vec<PendingNativeProviderRegistration>>,
    /// Virtual model registrations waiting to be applied.
    pub pending_virtual_model_registrations: std::sync::Mutex<Vec<PendingVirtualModelRegistration>>,
}

/// What `getExtensions()` answers: the loaded extensions, their load errors, and the shared queues.
#[derive(Clone, Debug, Default)]
pub struct LoadExtensionsResult {
    /// The extensions that loaded.
    pub extensions: Vec<LoadedExtension>,
    /// The extensions that did not, with why. A load failure is reported to the user and does not stop
    /// the session, which is why this is a list rather than a `Result`.
    pub errors: Vec<ExtensionLoadError>,
}

/// One extension that failed to load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionLoadError {
    /// The path that failed.
    pub path: String,
    /// Why.
    pub error: String,
}

/// The three answers this module reads from a resource loader.
///
/// `core/resource-loader.ts` is ported as `core::resource_loader::DefaultResourceLoader`, but that
/// type owns a `SettingsManager` and is therefore not `Send`, while this module's services are shared
/// across threads. The trait is the smaller, sendable view - and both hosts currently satisfy it with
/// an empty stand-in (`cli::session_builder::ServiceLoader`,
/// `modes::interactive::tui_renderer::EmptyResourceLoader`), so the extension list and flag
/// declarations this module reads are empty. `docs/REMAINING.md` records what that costs.
pub trait ResourceLoader: Send + Sync {
    /// The loaded extensions and their errors.
    fn extensions(&self) -> LoadExtensionsResult;

    /// The queues the loader shares with the runner, for this module to drain.
    ///
    /// `Arc` because the runner and this module both hold them: the loader creates them once and hands the
    /// same set to both.
    fn runtime_queues(&self) -> &Arc<ExtensionRuntimeQueues>;

    /// `reload()`: re-reads every resource from disk.
    ///
    /// The reload options carry a trust resolver in the original, which the caller supplies because it
    /// asks a user a question; a loader with no question to ask ignores it.
    fn reload(&self) -> Result<(), String>;
}

/// `CreateAgentSessionServicesOptions`.
pub struct CreateServicesOptions {
    /// The working directory, which is resolved before it is stored.
    pub cwd: String,
    /// The global config directory; [`crate::config::get_agent_dir`]'s answer when absent.
    pub agent_dir: Option<String>,
    /// The configuration store.
    ///
    /// Required, because `core/settings-manager.ts` is being ported beside this module: the concrete
    /// `SettingsManager` implements [`SettingsStore`], and passing it is one line. There is no default,
    /// because a stand-in that answered "no settings" would let a session start with the wrong model and
    /// the wrong tools and look correct.
    pub settings_manager: Arc<dyn SettingsStore>,
    /// A model runtime to reuse.
    pub model_runtime: Option<Arc<ModelRuntime>>,
    /// The runtime's built-in provider catalog, used only when this function builds the runtime.
    pub builtin_providers: Vec<Arc<dpi_ai::provider_registry::Provider>>,
    /// The runtime's composer, used only when this function builds the runtime.
    pub composer: Arc<dyn crate::core::model_runtime::ProviderComposer>,
    /// Cancellation for the runtime's create-time restore.
    pub model_runtime_signal: Option<dpi_ai_core::CancelToken>,
    /// `--flag` values from the command line, applied to the extensions' registered flags.
    pub extension_flag_values: Option<BTreeMap<String, JsonValue>>,
    /// A resource loader to reuse; one is created when absent.
    pub resource_loader: Option<Arc<dyn ResourceLoader>>,
}

impl std::fmt::Debug for CreateServicesOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CreateServicesOptions")
            .field("cwd", &self.cwd)
            .field("agent_dir", &self.agent_dir)
            .field("builtin_providers", &self.builtin_providers.len())
            .finish_non_exhaustive()
    }
}

/// The services one effective cwd runs against.
///
/// Infrastructure only: the session itself is created separately, so its options can be resolved against
/// these first.
pub struct AgentSessionServices {
    /// The resolved working directory.
    pub cwd: String,
    /// The resolved global config directory.
    pub agent_dir: String,
    /// Auth and model routing.
    pub model_runtime: Arc<ModelRuntime>,
    /// Configuration.
    pub settings_manager: Arc<dyn SettingsStore>,
    /// Skills, prompts, themes and extensions.
    pub resource_loader: Arc<dyn ResourceLoader>,
    /// What went wrong while building these, in the order it happened.
    pub diagnostics: Vec<AgentSessionRuntimeDiagnostic>,
}

impl std::fmt::Debug for AgentSessionServices {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentSessionServices")
            .field("cwd", &self.cwd)
            .field("agent_dir", &self.agent_dir)
            .field("diagnostics", &self.diagnostics.len())
            .finish_non_exhaustive()
    }
}

/// `applyExtensionFlagValues`: validate `--flag` values against the registered flags and store them.
///
/// Three answers per entry, and the third is the one that reads wrong: a `boolean` flag ignores the value
/// entirely and stores `true` (so `--verbose=false` turns it *on*), a `string` flag stores a string value,
/// and a string flag given a non-string value is an error, because that is a command line that asked for a
/// value it cannot have. Unknown names are collected and reported once, pluralised.
pub fn apply_extension_flag_values(
    loader: &dyn ResourceLoader,
    extension_flag_values: Option<&BTreeMap<String, JsonValue>>,
) -> Vec<AgentSessionRuntimeDiagnostic> {
    let mut registered: BTreeMap<String, ExtensionFlagType> = BTreeMap::new();
    for extension in &loader.extensions().extensions {
        for (name, flag_type) in &extension.flags {
            registered.insert(name.clone(), *flag_type);
        }
    }
    let queues = loader.runtime_queues();
    resolve_extension_flag_values(&registered, extension_flag_values, |name, value| {
        queues
            .flag_values
            .lock()
            .expect("extension flag values lock")
            .insert(name, value);
    })
}

/// The validation `applyExtensionFlagValues` performs, against a caller's flag table and store.
///
/// Split out because two hosts hold the same table different ways: the loader reaches it through
/// `getExtensions()`, and the session's extension binding holds the registered flags itself (their
/// registrations come from the QuickJS bridge, which the loader stub cannot see). Both must produce
/// the original's diagnostics and the original's stored values, so the rules are written once.
pub fn resolve_extension_flag_values(
    registered: &BTreeMap<String, ExtensionFlagType>,
    extension_flag_values: Option<&BTreeMap<String, JsonValue>>,
    mut store: impl FnMut(String, JsonValue),
) -> Vec<AgentSessionRuntimeDiagnostic> {
    let Some(extension_flag_values) = extension_flag_values else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    for (name, value) in extension_flag_values {
        let Some(flag_type) = registered.get(name).copied() else {
            unknown.push(name.clone());
            continue;
        };
        match flag_type {
            ExtensionFlagType::Boolean => store(name.clone(), JsonValue::Bool(true)),
            ExtensionFlagType::String => {
                if let JsonValue::String(text) = value {
                    store(name.clone(), JsonValue::String(text.clone()));
                } else {
                    diagnostics.push(
                        DiagnosticLevel::Error
                            .diagnostic(format!("Extension flag \"--{name}\" requires a value")),
                    );
                }
            }
        }
    }
    if !unknown.is_empty() {
        // `Unknown option${n === 1 ? "" : "s"}`: one name is singular, which is the original's pluralisation
        // and the reason this is not `{:?}` of the list.
        let plural = if unknown.len() == 1 { "" } else { "s" };
        let names: Vec<String> = unknown.iter().map(|name| format!("--{name}")).collect();
        diagnostics.push(
            DiagnosticLevel::Error
                .diagnostic(format!("Unknown option{plural}: {}", names.join(", "))),
        );
    }
    diagnostics
}

/// `createAgentSessionServices`: the cwd-bound services, plus what went wrong building them.
///
/// The order is the module's contract: runtime, settings, loader, extension registrations, refresh, flag
/// values. A caller that reorders these changes which registrations are visible to the refresh.
pub async fn create_agent_session_services(
    options: CreateServicesOptions,
) -> Result<AgentSessionServices, String> {
    let cwd = resolve_path(&options.cwd, "", &PathInputOptions::default());
    let agent_dir = match &options.agent_dir {
        Some(agent_dir) => resolve_path(agent_dir, "", &PathInputOptions::default()),
        None => crate::config::get_agent_dir(&crate::config::PackageInfo::defaults()),
    };
    let model_runtime = match options.model_runtime {
        Some(runtime) => runtime,
        None => Arc::new(ModelRuntime::build(
            ModelRuntimeOptions {
                auth_path: Some(format!("{agent_dir}/auth.json")),
                models_path: Some(Some(format!("{agent_dir}/models.json"))),
                signal: options.model_runtime_signal,
                ..ModelRuntimeOptions::default()
            },
            &agent_dir,
            options.builtin_providers,
            options.composer,
        )),
    };
    let settings_manager = options.settings_manager;
    // `SettingsManager.create(cwd, agentDir)` is the original's default, and it lives in
    // `core/settings-manager.ts`. `options.agent_dir` is not re-applied here because the manager was built
    // before this call, against the cwd the caller resolved for it.
    let _ = &cwd;
    let resource_loader = match options.resource_loader {
        Some(loader) => loader,
        None => {
            // `core/resource-loader.ts` is ported (`core/resource_loader.rs`); this is the caller's
            // omission, and the message names the argument rather than blaming the port. The loader is
            // a seam because a host may supply its own - the interactive mode keeps one whose reload
            // swaps the discovered resources in place.
            return Err(
                "this session was created without a resource loader; pass a `resource_loader` (the \
                 sendable view of `core::resource_loader`) so settings, skills, extensions and prompt \
                 templates can be discovered"
                    .to_owned(),
            );
        }
    };
    resource_loader.reload()?;

    let mut diagnostics: Vec<AgentSessionRuntimeDiagnostic> = Vec::new();
    let queues = resource_loader.runtime_queues();
    // Step 5: apply what the extensions queued while loading, then clear each queue. Clearing matters:
    // the loader is reused after a `/resume`, so a registration left in the queue would be applied twice.
    let pending = {
        let mut provider_registrations = queues
            .pending_provider_registrations
            .lock()
            .expect("pending provider registrations lock");
        std::mem::take(&mut *provider_registrations)
    };
    for registration in pending {
        if let Err(error) = model_runtime.register_provider(&registration.name, registration.config)
        {
            diagnostics.push(DiagnosticLevel::Error.diagnostic(format!(
                "Extension \"{}\" error: {error}",
                registration.extension_path
            )));
        }
    }
    let pending = {
        let mut native_registrations = queues
            .pending_native_provider_registrations
            .lock()
            .expect("pending native provider registrations lock");
        std::mem::take(&mut *native_registrations)
    };
    for registration in pending {
        let provider = match Arc::try_unwrap(registration.provider) {
            Ok(provider) => provider,
            Err(provider) => {
                // A registration that is still shared cannot be moved into the runtime; rebuilding it is
                // the only way to keep the runtime's own copy, and it keeps the failure at registration
                // time rather than at request time.
                match dpi_ai::provider_registry::Provider::create(
                    dpi_ai::provider_registry::CreateProviderOptions {
                        id: provider.id.clone(),
                        name: Some(provider.name.clone()),
                        models: provider.all_models().to_vec(),
                        auth: provider.auth.clone(),
                        api: match &provider.api {
                            dpi_ai::provider_registry::ApiImplementations::Single(streams) => {
                                dpi_ai::provider_registry::ApiImplementations::Single(Arc::clone(
                                    streams,
                                ))
                            }
                            dpi_ai::provider_registry::ApiImplementations::ByApi(by_api) => {
                                let mut copied = dpi_ai_core::json::OrderedMap::new();
                                for (api, streams) in by_api.iter() {
                                    copied.insert(api, Arc::clone(streams));
                                }
                                dpi_ai::provider_registry::ApiImplementations::ByApi(copied)
                            }
                        },

                        classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
                    },
                ) {
                    Ok(provider) => provider,
                    Err(error) => {
                        diagnostics.push(DiagnosticLevel::Error.diagnostic(format!(
                            "Extension \"{}\" error: {error}",
                            registration.extension_path
                        )));
                        continue;
                    }
                }
            }
        };
        if let Err(error) = model_runtime.register_native_provider(provider) {
            diagnostics.push(DiagnosticLevel::Error.diagnostic(format!(
                "Extension \"{}\" error: {error}",
                registration.extension_path
            )));
        }
    }
    let pending = {
        let mut virtual_registrations = queues
            .pending_virtual_model_registrations
            .lock()
            .expect("pending virtual model registrations lock");
        std::mem::take(&mut *virtual_registrations)
    };
    for registration in pending {
        let provider_id = registration
            .definition
            .catalog_entry
            .provider
            .as_str()
            .to_owned();
        if let Err(error) =
            model_runtime.register_virtual_model(&provider_id, registration.definition)
        {
            diagnostics.push(DiagnosticLevel::Error.diagnostic(format!(
                "Extension \"{}\" error: {error}",
                registration.extension_path
            )));
        }
    }
    // Step 6: refresh without the network, then report `models.json` as a warning. A warning rather than an
    // error because the runtime keeps working without the file's models, and an error would make the CLI
    // exit over a file it can ignore.
    let _ = model_runtime.refresh(None, Some(false)).await;
    if let Some(error) = model_runtime.get_error() {
        diagnostics
            .push(DiagnosticLevel::Warning.diagnostic(format!("models.json error: {error}")));
    }
    // Step 7.
    diagnostics.extend(apply_extension_flag_values(
        resource_loader.as_ref(),
        options.extension_flag_values.as_ref(),
    ));

    Ok(AgentSessionServices {
        cwd,
        agent_dir,
        model_runtime,
        settings_manager,
        resource_loader,
        diagnostics,
    })
}

/// `CreateAgentSessionFromServicesOptions`: what a session needs once the services exist.
pub struct SessionFromServicesOptions {
    /// The services, which fix the cwd, the runtime and the loader.
    pub services: AgentSessionServices,
    /// The transcript store.
    pub session_manager: Arc<dyn SessionTargets>,
    /// The model to start on; the settings' default when absent.
    pub model: Option<dpi_ai_core::Model>,
    /// The thinking level; the settings' default when absent.
    pub thinking_level: Option<dpi_ai_core::ModelThinkingLevel>,
    /// The surfaces to enable, when restricted.
    pub tool_names: Option<Vec<String>>,
    /// Tools to hide, by name or pattern.
    pub exclude_tool_names: Option<Vec<String>>,
    /// Whether to suppress the default tools.
    pub no_tools: Option<crate::core::sdk::NoTools>,
}

impl std::fmt::Debug for SessionFromServicesOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionFromServicesOptions")
            .field("cwd", &self.services.cwd)
            .finish_non_exhaustive()
    }
}

/// `createAgentSessionFromServices`: delegate to the session factory with the services resolved.
///
/// The whole body is the option mapping - that is what the original does - and the mapping is the point:
/// the session is created against *these* services, so a caller that resolved a model against the target
/// cwd's runtime gets a session on that runtime.
pub async fn create_agent_session_from_services(
    options: SessionFromServicesOptions,
    settings_manager: Arc<dyn crate::core::sdk::SessionSettings>,
    host: crate::core::agent_session::SessionDependencies,
) -> Result<crate::core::sdk::CreateAgentSessionResult, String> {
    crate::core::sdk::create_agent_session(
        crate::core::sdk::CreateAgentSessionOptions {
            cwd: Some(options.services.cwd.clone()),
            agent_dir: Some(options.services.agent_dir.clone()),
            model_runtime: Some(Arc::clone(&options.services.model_runtime)),
            model: options.model,
            thinking_level: options.thinking_level,
            tools: options.tool_names,
            exclude_tools: options.exclude_tool_names,
            no_tools: options.no_tools,
            ..crate::core::sdk::CreateAgentSessionOptions::default()
        },
        options.session_manager,
        settings_manager,
        host,
    )
    .await
}
