// CLI `pi auth login <provider>` command, ported from `cli/auth-login.ts`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai::auth::{
    AuthEvent, AuthInteraction, AuthPrompt, AuthSelectOption, AuthType, Credential, LoginOptions,
    ModelsError, ModelsErrorCode,
};
use dpi_ai::provider_registry::Provider;
use dpi_tui::transform::replace_control_characters;

use crate::cli::auth_terminal::{AuthOutput, LoginTerminal};
use crate::config::{DEFAULT_APP_NAME, PackageInfo, get_auth_path};
use crate::core::model_runtime::{CredentialOperation, ModelRuntime};
use crate::extensions::mcp::config::add_mcp_server_config;
use crate::provider_matching::{ProviderIdentity, find_matching_providers};
use crate::radius::RADIUS_PROVIDER_ID;
use crate::radius_mcp::plan_radius_mcp_server;
use crate::utils::web_url::{display_url, web_url};

const AUTH_LOGIN_USAGE: &str = "dpi auth login <provider> [--api-key] [--no-browser]";

/// Options injected into [`run_auth_login`] so tests can drive a scripted terminal.
pub struct AuthLoginOptions<'a> {
    pub model_runtime: &'a ModelRuntime,
    pub terminal: Arc<dyn LoginTerminal + Send + Sync>,
    pub agent_dir: &'a str,
    pub cwd: &'a str,
    pub get_device_id: Arc<dyn Fn() -> String + Send + Sync>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LoginRequest {
    provider_ref: String,
    api_key: bool,
    browser: bool,
}

struct ProviderRef<'a>(&'a Arc<Provider>);

impl ProviderIdentity for ProviderRef<'_> {
    fn provider_id(&self) -> &str {
        &self.0.id
    }

    fn provider_name(&self) -> &str {
        &self.0.name
    }
}

fn parse_login_request(args: &[String]) -> Result<LoginRequest, String> {
    let mut provider_ref = String::new();
    let mut api_key = false;
    let mut browser = true;

    for arg in args {
        if arg == "--api-key" {
            api_key = true;
        } else if arg == "--no-browser" {
            browser = false;
        } else if arg.starts_with('-') || !provider_ref.is_empty() {
            return Err(format!("Usage: {AUTH_LOGIN_USAGE}"));
        } else {
            provider_ref = arg.clone();
        }
    }

    if provider_ref.is_empty() {
        return Err(format!("Usage: {AUTH_LOGIN_USAGE}"));
    }
    if api_key && !browser {
        return Err(
            "--no-browser only applies to account sign-in; omit it with --api-key.".to_owned(),
        );
    }
    Ok(LoginRequest {
        provider_ref,
        api_key,
        browser,
    })
}

fn select_auth_type(provider: &Provider, api_key: bool) -> Result<AuthType, String> {
    let has_oauth = provider.auth.oauth.is_some();
    let has_api_key_login = provider.auth.api_key.is_some();
    if !api_key && has_oauth {
        return Ok(AuthType::OAuth);
    }
    if has_api_key_login && (!api_key || !has_oauth || provider.auth.api_key.is_some()) {
        return Ok(AuthType::ApiKey);
    }
    if api_key && has_oauth {
        return Err(format!(
            "{} has no API key login. Omit --api-key to sign in.",
            provider.name
        ));
    }
    let method = provider
        .auth
        .api_key
        .as_ref()
        .map(|k| k.name())
        .unwrap_or("ambient credentials");
    Err(format!(
        "{} is configured outside {DEFAULT_APP_NAME} ({method}).",
        provider.name
    ))
}

struct CliLoginInteraction {
    provider_id: String,
    auth_type: AuthType,
    request: LoginRequest,
    terminal: Arc<dyn LoginTerminal + Send + Sync>,
    skipped_methods: Mutex<Vec<String>>,
}

impl CliLoginInteraction {
    async fn select_in_terminal(
        &self,
        message: &str,
        options: &[AuthSelectOption],
    ) -> Result<String, ModelsError> {
        self.terminal.write(message);
        for (index, opt) in options.iter().enumerate() {
            let desc = opt
                .description
                .as_deref()
                .map(|d| format!(" - {d}"))
                .unwrap_or_default();
            self.terminal
                .write(&format!("  {}. {}{desc}", index + 1, opt.label));
        }
        loop {
            let answer = self
                .terminal
                .question(&format!("Select 1-{}: ", options.len()), None)
                .await
                .map_err(|err| ModelsError::new(ModelsErrorCode::Auth, err.to_string()))?;
            let trimmed = answer.trim();
            if let Ok(num) = trimmed.parse::<usize>()
                && num >= 1
                && let Some(opt) = options.get(num - 1)
            {
                return Ok(opt.id.clone());
            }
            self.terminal
                .write(&format!("Enter a number from 1 to {}.", options.len()));
        }
    }
}

#[async_trait]
impl AuthInteraction for CliLoginInteraction {
    async fn prompt(&self, prompt: &AuthPrompt) -> Result<String, ModelsError> {
        match prompt {
            AuthPrompt::Select { message, options } => {
                if self.auth_type == AuthType::ApiKey || options.is_empty() {
                    return self.select_in_terminal(message, options).await;
                }
                let first = &options[0];
                let others = &options[1..];
                if self.request.browser {
                    *self.skipped_methods.lock().expect("skipped lock") =
                        others.iter().map(|o| o.label.clone()).collect();
                    return Ok(first.id.clone());
                }
                match others.len() {
                    0 => Ok(first.id.clone()),
                    1 => {
                        let only_other = &others[0];
                        self.terminal
                            .write(&format!("{message} {}", only_other.label));
                        Ok(only_other.id.clone())
                    }
                    _ => self.select_in_terminal(message, others).await,
                }
            }
            AuthPrompt::Secret {
                message,
                placeholder,
            } => {
                let suffix = placeholder
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|p| format!(" ({p})"))
                    .unwrap_or_default();
                self.terminal
                    .secret(&format!("{message}{suffix}: "), None)
                    .await
                    .map_err(|err| ModelsError::new(ModelsErrorCode::Auth, err.to_string()))
            }
            AuthPrompt::Text {
                message,
                placeholder,
            }
            | AuthPrompt::ManualCode {
                message,
                placeholder,
            } => {
                let suffix = placeholder
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|p| format!(" ({p})"))
                    .unwrap_or_default();
                self.terminal
                    .question(&format!("{message}{suffix}: "), None)
                    .await
                    .map_err(|err| ModelsError::new(ModelsErrorCode::Auth, err.to_string()))
            }
        }
    }

    fn notify(&self, event: AuthEvent) {
        match event {
            AuthEvent::AuthUrl { url, instructions } => {
                self.terminal.write(&format!(
                    "Open this URL to sign in:\n  {}",
                    display_url(&url)
                ));
                if let Some(instr) = instructions {
                    self.terminal.write(&instr);
                }
                if let Some(target) = web_url(&url)
                    && self.request.browser
                {
                    self.terminal.open_url(&target);
                }
                let skipped = self.skipped_methods.lock().expect("skipped lock");
                let rerun = format!(
                    "\"{DEFAULT_APP_NAME} auth login {} --no-browser\"",
                    self.provider_id
                );
                if skipped.len() == 1 {
                    self.terminal
                        .write(&format!("To use \"{}\" instead, run {rerun}", skipped[0]));
                } else if skipped.len() > 1 {
                    let labels = skipped
                        .iter()
                        .map(|label| format!("\"{label}\""))
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.terminal.write(&format!(
                        "Other sign-in methods: {labels}. Run {rerun} to choose one."
                    ));
                }
            }
            AuthEvent::DeviceCode {
                user_code,
                verification_uri,
                open_browser_on_confirm,
                ..
            } => {
                self.terminal.write(&format!(
                    "Open {} and enter code: {user_code}",
                    display_url(&verification_uri)
                ));
                if let Some(target) = web_url(&verification_uri)
                    && self.request.browser
                    && open_browser_on_confirm != Some(false)
                {
                    self.terminal.open_url(&target);
                }
                self.terminal.write("Waiting for authentication...");
            }
            AuthEvent::Info { message, links } => {
                self.terminal.write(&message);
                for link in links {
                    let prefix = link
                        .label
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|l| format!("{l}: "))
                        .unwrap_or_default();
                    self.terminal
                        .write(&format!("  {prefix}{}", display_url(&link.url)));
                }
            }
            AuthEvent::Progress { message } => {
                self.terminal.write(&message);
            }
        }
    }
}

async fn refresh_provider_catalog(
    provider: &Provider,
    model_runtime: &ModelRuntime,
    terminal: &dyn AuthOutput,
) {
    let provider_list = vec![provider.id.clone()];
    let result = model_runtime.refresh(Some(&provider_list), None).await;
    if result.aborted {
        terminal.write(&format!(
            "The {} model catalog refresh timed out; {DEFAULT_APP_NAME} refreshes it on next start.",
            provider.name
        ));
    } else if !result.errors.is_empty() {
        terminal.write(&format!(
            "The {} model catalog could not be refreshed; {DEFAULT_APP_NAME} retries on next start.",
            provider.name
        ));
    }
}

fn configure_radius_mcp_server(provider: &Provider, options: &AuthLoginOptions<'_>) {
    let Some(plan) = plan_radius_mcp_server(
        &provider.id,
        Path::new(options.agent_dir),
        Path::new(options.cwd),
    ) else {
        return;
    };
    match add_mcp_server_config(&plan.mcp_path, &plan.name, &plan.config) {
        Ok(replaced) => {
            let verb = if replaced { "Updated" } else { "Added" };
            options.terminal.write(&format!(
                "{verb} MCP server \"{}\" in {} to use the {} login.",
                plan.name,
                plan.mcp_path.display(),
                provider.name
            ));
        }
        Err(err) => {
            options.terminal.error(&format!(
                "Could not update {}: {err}",
                plan.mcp_path.display()
            ));
        }
    }
}

/// Runs `dpi auth login <provider>` in the terminal and returns the exit code.
pub async fn run_auth_login(args: &[String], options: &AuthLoginOptions<'_>) -> i32 {
    let terminal = &options.terminal;
    let request = match parse_login_request(args) {
        Ok(req) => req,
        Err(msg) => {
            terminal.error(&msg);
            return 1;
        }
    };

    let all_providers = options.model_runtime.get_providers();
    let wrapped: Vec<ProviderRef<'_>> = all_providers.iter().map(ProviderRef).collect();
    let Some(provider) = find_matching_providers(&wrapped, &request.provider_ref)
        .first()
        .map(|entry| Arc::clone(entry.0))
    else {
        let mut login_ids: Vec<&str> = all_providers
            .iter()
            .filter(|p| p.auth.oauth.is_some() || p.auth.api_key.is_some())
            .map(|p| p.id.as_str())
            .collect();
        login_ids.sort_unstable();
        terminal.error(&format!(
            "Unknown provider \"{}\".",
            replace_control_characters(&request.provider_ref)
        ));
        terminal.error(&format!("Providers: {}", login_ids.join(", ")));
        return 1;
    };

    if !terminal.interactive() {
        terminal.error(&format!(
            "\"{AUTH_LOGIN_USAGE}\" requires an interactive terminal"
        ));
        return 1;
    }

    let auth_type = match select_auth_type(&provider, request.api_key) {
        Ok(t) => t,
        Err(msg) => {
            terminal.error(&msg);
            return 1;
        }
    };

    let interaction = CliLoginInteraction {
        provider_id: provider.id.clone(),
        auth_type,
        request: request.clone(),
        terminal: Arc::clone(terminal),
        skipped_methods: Mutex::new(Vec::new()),
    };

    let cred_result: Result<Credential, String> = match auth_type {
        AuthType::OAuth => match provider.auth.oauth.as_ref() {
            Some(oauth) => {
                let login_opts = LoginOptions {
                    device_id: Some((options.get_device_id)()),
                    agent_name: Some(DEFAULT_APP_NAME.to_owned()),
                };
                oauth
                    .login(&interaction, Some(&login_opts))
                    .await
                    .map(Credential::from)
                    .map_err(|err| err.message)
            }
            None => Err(format!("{} has no OAuth login flow", provider.name)),
        },
        AuthType::ApiKey => match provider.auth.api_key.as_ref() {
            Some(api_key) => match api_key.login(&interaction).await {
                Ok(Some(cred)) => Ok(Credential::from(cred)),
                Ok(None) => Err(format!(
                    "{} has no interactive API key login",
                    provider.name
                )),
                Err(err) => Err(err.message),
            },
            None => Err(format!("{} has no API key login flow", provider.name)),
        },
    };

    let credential = match cred_result {
        Ok(c) => c,
        Err(message) => {
            if message == "Login cancelled" {
                terminal.error("Login cancelled.");
            } else {
                terminal.error(&format!("Failed to log in to {}: {message}", provider.name));
            }
            return 1;
        }
    };

    if let Err(sync_err) = options
        .model_runtime
        .commit_credential(&provider.id, CredentialOperation::Login, Some(&credential))
        .await
    {
        terminal.error(&format!(
            "Logged in to {}, but local model state could not be synchronized: {}",
            provider.name,
            sync_err.message()
        ));
        return 1;
    }

    let auth_path = get_auth_path(&PackageInfo::defaults());
    let summary = if auth_type == AuthType::OAuth {
        format!("Logged in to {}", provider.name)
    } else {
        format!("Saved API key for {}", provider.name)
    };
    terminal.write(&format!("{summary}. Credentials saved to {auth_path}"));

    refresh_provider_catalog(&provider, options.model_runtime, terminal.as_ref()).await;
    if provider.id == RADIUS_PROVIDER_ID {
        configure_radius_mcp_server(&provider, options);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_login_flags_and_rejects_conflicting_combination() {
        let valid = parse_login_request(&["anthropic".into(), "--no-browser".into()])
            .expect("valid request");
        assert_eq!(valid.provider_ref, "anthropic");
        assert!(!valid.browser);
        assert!(!valid.api_key);

        let err = parse_login_request(&[
            "anthropic".into(),
            "--api-key".into(),
            "--no-browser".into(),
        ])
        .expect_err("must reject");
        assert!(err.contains("--no-browser"));
    }
}
