// `core/`: the agent, its session, and the policy around them.
//
// One module per original file, at the mirrored path. `agent_session/` is the port's split of the
// original's single 4,579-line class; `core/extensions/` is the contract plus the JavaScript engine.

pub mod agent_session;
pub mod agent_session_runtime;
pub mod agent_session_services;
pub mod auth_guidance;
pub mod bash_executor;
pub mod bug_report;
pub mod bug_report_upload;
pub mod client_identity;
pub mod crash_log;

// The original's barrel and its modules: `compaction/compaction.ts` is the same name as the directory,
// which is the original's own layout. The lint that dislikes it is allowed here because renaming the
// module would make a diff against the original a rename rather than a translation.
pub mod compaction {
    pub mod branch_summarization;
    #[allow(clippy::module_inception)]
    pub mod compaction;
    pub mod estimate;
    pub mod index;
    pub mod summarize;
    pub mod utils;
}

pub mod exec;
pub mod model_resolver;
pub mod prompt_templates;
pub mod skills;

pub mod export_html {
    pub mod ansi_to_html;
    pub mod index;
    pub mod tool_renderer;
}

pub mod extensions {
    pub mod dpi_ai_extension_view;
    pub mod index;
    pub mod loader;
    pub mod model_access;
    pub mod runner;
    pub mod runtime_binding;
    pub mod session_access;
    pub mod types;
    pub mod virtual_modules;
    pub mod wrapper;
}

pub mod package_manager;
pub mod resource_loader;

pub mod footer_data_provider;
pub mod http_dispatcher;
pub mod model_runtime;
pub mod nested_tool_calls;
pub mod runtime_credentials;
pub mod sdk;
pub mod session_export;
pub mod session_exporter;
pub mod settings_diagnostics;

// The data layer: credentials, the `models.json` overlay, virtual models and the remote catalog.
// Ported as one block because they compose each other in the order they appear here: `auth_storage`
// is a leaf, `models_store` a leaf, `virtual_models` builds on `models_store`, `provider_composer`
// on `virtual_models`, and `model_registry` is the facade over the runtime that uses all of them.
pub mod auth_storage;
pub mod cache_stats;
/// Keeping one prompt cache entry alive: `core/cache-warmer.ts`.
pub mod cache_warmer;
pub mod model_registry;
pub mod models_store;
pub mod provider_composer;
pub mod remote_catalog_provider;
pub mod virtual_models;

pub mod tools;

pub mod usage_totals;

// The prompt and keybinding layer: the extension runner and the session both read these, and each is
// a leaf against `dpi-tui`'s binding model rather than a second one.
pub mod key_id_schema;
pub mod keybindings;
pub mod keybindings_schema;
pub mod project_trust;
pub mod slash_commands;
pub mod source_info;
pub mod system_prompt;
