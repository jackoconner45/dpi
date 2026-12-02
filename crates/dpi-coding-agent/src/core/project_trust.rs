// Project trust decision resolution (trust store, extensions hook, and UI prompt), ported from
// `core/project-trust.ts`.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use crate::config::{DEFAULT_APP_NAME, DEFAULT_CONFIG_DIR_NAME};
use crate::core::extensions::runner::ExtensionRunner;
use crate::extensions::TrustDecision;
use crate::settings_defaults::SETTINGS_DEFAULTS;
use crate::trust_manager::{
    ProjectTrustDecision, ProjectTrustOption, ProjectTrustStore, get_project_trust_options,
    has_trust_requiring_project_resources,
};

/// Active execution mode (`interactive`, `print`, `json`, or `rpc`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppMode {
    Interactive,
    Print,
    Json,
    Rpc,
}

impl AppMode {
    /// Wire spelling of the mode.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            AppMode::Interactive => "interactive",
            AppMode::Print => "print",
            AppMode::Json => "json",
            AppMode::Rpc => "rpc",
        }
    }
}

/// Callback invoked when project trust requires interactive confirmation.
pub type SelectTrustOptionFn<'a> = Box<
    dyn FnMut(&str, &[ProjectTrustOption]) -> Pin<Box<dyn Future<Output = Option<usize>> + 'a>>
        + 'a,
>;

/// Inputs to [`resolve_project_trusted`].
pub struct ResolveProjectTrustedOptions<'a> {
    /// Working directory to check.
    pub cwd: &'a Path,
    /// Home directory used to avoid gating `~/.agents/skills`.
    pub home_dir: &'a Path,
    /// Persistent `trust.json` store.
    pub trust_store: &'a ProjectTrustStore,
    /// Explicit CLI override (`--trust` / `--no-trust`).
    pub trust_override: Option<bool>,
    /// Configured `defaultProjectTrust` (`"ask"`, `"always"`, `"never"`).
    pub default_project_trust: Option<&'a str>,
    /// Loaded extensions (checked for `project_trust` handlers).
    pub extensions: Option<&'a mut ExtensionRunner>,
    /// Whether an interactive/blocking UI prompt can be shown.
    pub has_ui: bool,
    /// Optional selector UI prompt callback.
    pub select_option: Option<SelectTrustOptionFn<'a>>,
    /// Error reporter for extension errors.
    pub on_extension_error: Option<&'a mut dyn FnMut(&str)>,
}

/// Prompt title displayed when asking the user whether to trust `cwd`.
#[must_use]
pub fn format_project_trust_prompt(cwd: &str) -> String {
    format!(
        "Trust project folder?\n{cwd}\n\nThis allows {DEFAULT_APP_NAME} to load {DEFAULT_CONFIG_DIR_NAME} settings and resources, install missing project packages, and execute project extensions."
    )
}

fn to_store_decision(trusted: bool) -> ProjectTrustDecision {
    if trusted {
        ProjectTrustDecision::Trusted
    } else {
        ProjectTrustDecision::Untrusted
    }
}

/// Resolve whether project resources under `options.cwd` are trusted.
pub async fn resolve_project_trusted(
    mut options: ResolveProjectTrustedOptions<'_>,
) -> Result<bool, String> {
    if let Some(override_val) = options.trust_override {
        return Ok(override_val);
    }
    if !has_trust_requiring_project_resources(options.cwd, options.home_dir) {
        return match options.trust_store.get(options.cwd) {
            Ok(ProjectTrustDecision::Trusted) => Ok(true),
            Ok(ProjectTrustDecision::Untrusted) => Ok(false),
            Ok(ProjectTrustDecision::Unset) => Ok(true),
            Err(err) => Err(err.to_string()),
        };
    }

    if let Some(runner) = options.extensions.as_deref_mut() {
        let cwd_str = options.cwd.to_string_lossy().into_owned();
        let before_errs = runner.errors().len();
        let answer = runner.emit_project_trust(&cwd_str).await;
        if let Some(report) = options.on_extension_error.as_deref_mut() {
            for err in &runner.errors()[before_errs..] {
                report(&format!(
                    "Extension \"{}\" project_trust error: {}",
                    err.extension, err.message
                ));
            }
        }
        if let Some(ans) = answer {
            let trusted = ans.trusted == TrustDecision::Yes;
            if ans.remember {
                options
                    .trust_store
                    .set(options.cwd, to_store_decision(trusted))
                    .map_err(|e| e.to_string())?;
            }
            return Ok(trusted);
        }
    }

    match options.trust_store.get(options.cwd) {
        Ok(ProjectTrustDecision::Trusted) => return Ok(true),
        Ok(ProjectTrustDecision::Untrusted) => return Ok(false),
        Ok(ProjectTrustDecision::Unset) => {}
        Err(err) => return Err(err.to_string()),
    }

    let default_policy = options
        .default_project_trust
        .unwrap_or(SETTINGS_DEFAULTS.default_project_trust);
    match default_policy {
        "always" => return Ok(true),
        "never" => return Ok(false),
        _ => {}
    }

    if !options.has_ui {
        return Ok(false);
    }

    let Some(mut select_option) = options.select_option else {
        return Ok(false);
    };
    let cwd_str = options.cwd.to_string_lossy().into_owned();
    let choices = get_project_trust_options(&cwd_str, true);
    let prompt = format_project_trust_prompt(&cwd_str);
    if let Some(idx) = select_option(&prompt, &choices).await
        && let Some(selected) = choices.get(idx)
    {
        if !selected.updates.is_empty() {
            options
                .trust_store
                .set_many(&selected.updates)
                .map_err(|e| e.to_string())?;
        }
        return Ok(selected.trusted);
    }
    Ok(false)
}
