// The `/login` and `/logout` selection steps, and the lines those flows show.
//
// `showOAuthSelector`, `showLoginAuthTypeSelector`, `showLoginProviderSelector` and
// `handleLoginCommand` in `interactive-mode.ts` are a chain of menus: an auth-type menu, a provider
// picker, then the dialog for the chosen provider. The menus are pure data (labels, filtered provider
// rows, a title), so this module decides *what to show next* and the host only mounts it. That keeps the
// chain testable without a terminal, and it is why the flow is a [`LoginStep`] rather than a callback
// tree.
//
// The messages come from the original character for character: a failure names the provider, a success
// names the file the credential was written to, and a logout distinguishes an OAuth session from a stored
// API key because the two are different things to remove.

use std::sync::Arc;

use dpi_ai::auth::{AuthCheckType, AuthType, CredentialInfo};
use dpi_ai::provider_registry::Provider;

use crate::config::{DEFAULT_APP_NAME, PackageInfo, get_auth_path};
use crate::core::model_runtime::ModelRuntime;
use crate::modes::interactive::components::oauth_selector::{
    AuthSelectorProvider, AuthSelectorStatus,
};
use crate::preferred_providers::compare_providers;
use crate::radius::RADIUS_PROVIDER_ID;

/// The auth state one provider reports, which the login options read.
///
/// `ModelRuntime` answers it; the trait exists so the option builder can be exercised with a scripted
/// answer rather than a live runtime.
pub trait ProviderAuthState {
    /// Whether a credential is configured, and where it came from.
    fn auth_status(&self, provider_id: &str) -> ProviderAuthSnapshot;
    /// Whether the provider authenticates through OAuth, which decides the status' type.
    fn is_using_oauth(&self, provider_id: &str) -> bool;
}

/// The part of a provider's auth status the login options use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderAuthSnapshot {
    /// Whether a credential exists.
    pub configured: bool,
    /// The source a configured credential names.
    pub source: Option<String>,
    /// A human-readable label, preferred over the source.
    pub label: Option<String>,
    /// Whether the source is the stored credential file.
    pub stored: bool,
}

impl ProviderAuthState for ModelRuntime {
    fn auth_status(&self, provider_id: &str) -> ProviderAuthSnapshot {
        let status = self.get_provider_auth_status(provider_id);
        ProviderAuthSnapshot {
            configured: status.configured,
            source: status.source.map(|source| source.as_str().to_owned()),
            label: status.label.clone(),
            stored: matches!(
                status.source,
                Some(crate::core::model_runtime::AuthSource::Stored)
            ),
        }
    }

    fn is_using_oauth(&self, provider_id: &str) -> bool {
        ModelRuntime::is_using_oauth(self, provider_id)
    }
}

/// One row of the login menus, with the account flow's own label.
///
/// The original passes the provider's auth object around and reads `method.loginLabel` for the
/// auth-type menu, so the label cannot be recovered from the rendered row; it is carried beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginOption {
    /// The picker row.
    pub row: AuthSelectorProvider,
    /// `method.loginLabel` for an account row.
    pub login_label: Option<String>,
}

impl crate::provider_matching::ProviderIdentity for AuthSelectorProvider {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn provider_name(&self) -> &str {
        &self.name
    }
}

fn check_type(auth_type: AuthType) -> AuthCheckType {
    match auth_type {
        AuthType::OAuth => AuthCheckType::OAuth,
        AuthType::ApiKey => AuthCheckType::ApiKey,
    }
}

fn option_for(
    provider: &Provider,
    auth_type: AuthType,
    status: Option<AuthSelectorStatus>,
    subscription: Option<bool>,
) -> LoginOption {
    let (method_name, login_label) = match auth_type {
        AuthType::OAuth => provider.auth.oauth.as_ref().map_or((None, None), |auth| {
            (
                Some(auth.name().to_owned()),
                auth.login_label().map(str::to_owned),
            )
        }),
        AuthType::ApiKey => (
            provider
                .auth
                .api_key
                .as_ref()
                .map(|auth| auth.name().to_owned()),
            None,
        ),
    };
    LoginOption {
        row: AuthSelectorProvider {
            id: provider.id.clone(),
            name: provider.name.clone(),
            auth_type,
            method_name,
            status,
            subscription,
        },
        login_label,
    }
}

/// `getLoginProviderOptions`: every way to authenticate, filtered to one auth type when asked.
///
/// A provider with both flows contributes two rows, account first, and the sort is stable so that order
/// survives `compareProviders`. The status is attached to both rows because it describes the provider's
/// current credential, not the flow.
#[must_use]
pub fn login_options(
    providers: &[Arc<Provider>],
    state: &dyn ProviderAuthState,
    auth_type: Option<AuthType>,
) -> Vec<LoginOption> {
    let mut options = Vec::new();
    for provider in providers {
        let snapshot = state.auth_status(&provider.id);
        let status = if snapshot.configured {
            Some(AuthSelectorStatus::Configured {
                kind: check_type(if state.is_using_oauth(&provider.id) {
                    AuthType::OAuth
                } else {
                    AuthType::ApiKey
                }),
                source: snapshot.label.clone().or(snapshot.source.clone()),
            })
        } else if snapshot.stored {
            Some(AuthSelectorStatus::Unresolved)
        } else {
            None
        };
        let subscription = provider
            .auth
            .oauth
            .as_ref()
            .map(|auth| auth.is_subscription());
        if auth_type.is_none_or(|wanted| wanted == AuthType::OAuth) && provider.auth.oauth.is_some()
        {
            options.push(option_for(
                provider,
                AuthType::OAuth,
                status.clone(),
                subscription,
            ));
        }
        if auth_type.is_none_or(|wanted| wanted == AuthType::ApiKey)
            && provider.auth.api_key.is_some()
        {
            options.push(option_for(provider, AuthType::ApiKey, status, subscription));
        }
    }
    options.sort_by(|left, right| compare_providers(&left.row, &right.row));
    options
}

/// The rows a picker mounts: [`LoginOption`] without the label the menu reads.
#[must_use]
pub fn rows(options: &[LoginOption]) -> Vec<AuthSelectorProvider> {
    options.iter().map(|option| option.row.clone()).collect()
}

fn auth_type_of(kind: &str) -> Option<AuthType> {
    match kind {
        "oauth" => Some(AuthType::OAuth),
        "api_key" => Some(AuthType::ApiKey),
        _ => None,
    }
}

/// `getLogoutProviderOptions`: only the credentials the file holds, which is what `/logout` can remove.
#[must_use]
pub fn logout_options(
    credentials: Vec<CredentialInfo>,
    providers: &[Arc<Provider>],
) -> Vec<AuthSelectorProvider> {
    let mut options: Vec<AuthSelectorProvider> = credentials
        .into_iter()
        .filter_map(|credential| {
            let auth_type = auth_type_of(&credential.kind)?;
            let provider = providers
                .iter()
                .find(|provider| provider.id == credential.provider_id);
            Some(AuthSelectorProvider {
                id: credential.provider_id.clone(),
                name: provider.map_or_else(
                    || credential.provider_id.clone(),
                    |provider| provider.name.clone(),
                ),
                auth_type,
                method_name: None,
                status: Some(AuthSelectorStatus::Configured {
                    kind: check_type(auth_type),
                    source: Some("stored credential".to_owned()),
                }),
                subscription: provider
                    .and_then(|provider| provider.auth.oauth.as_ref())
                    .map(|auth| auth.is_subscription()),
            })
        })
        .collect();
    options.sort_by(compare_providers);
    options
}

/// One row of the auth-type menu: the label the original shows and what choosing it means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthTypeChoice {
    /// The row's text.
    pub label: String,
    /// The flow it starts.
    pub auth_type: AuthType,
}

/// What the login flow shows next.
#[derive(Clone, Debug, PartialEq)]
pub enum LoginStep {
    /// The auth-type menu.
    AuthType {
        /// `Select authentication method for {name}:` or `Select authentication method:`.
        title: String,
        /// The rows, in the original's order.
        choices: Vec<AuthTypeChoice>,
    },
    /// The provider picker, optionally pre-filtered.
    Providers {
        /// The rows.
        providers: Vec<AuthSelectorProvider>,
        /// The initial search text.
        search: Option<String>,
    },
    /// Start one provider's login without another menu.
    Direct(LoginOption),
    /// A status line instead of a menu: `No login methods available.`, the three empty lists, or the
    /// message a reference that matches nothing gets.
    Status(String),
}

/// The account row's label: the provider's own `loginLabel`, else the original's fallback.
fn subscription_label(options: &[LoginOption]) -> String {
    options
        .iter()
        .find(|option| option.row.auth_type == AuthType::OAuth)
        .and_then(|option| option.login_label.clone())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| "Sign in with an account".to_owned())
}

/// The Radius row's label, which appends the provider's status suffix.
fn radius_label(option: &LoginOption) -> String {
    format!(
        "Sign in with {}{}",
        option.row.name,
        crate::modes::interactive::components::oauth_selector::format_auth_selector_provider_status(
            &option.row
        )
    )
}

/// `showLoginAuthTypeSelector`: the first menu, or a direct login when the caller already narrowed to one
/// provider with one flow.
///
/// `scoped` is whether the menu belongs to a single provider (`providerOptions` in the original), which
/// both changes the title and suppresses the Radius row: Radius is a top-level entry.
#[must_use]
pub fn auth_type_step(all_options: &[LoginOption], scoped: Option<&[LoginOption]>) -> LoginStep {
    let radius = if scoped.is_some() {
        None
    } else {
        all_options.iter().find(|option| {
            option.row.id == RADIUS_PROVIDER_ID && option.row.auth_type == AuthType::OAuth
        })
    };
    let menu_options = scoped.unwrap_or(all_options);
    let mut choices = Vec::new();
    if menu_options
        .iter()
        .any(|option| option.row.auth_type == AuthType::OAuth)
    {
        choices.push(AuthTypeChoice {
            label: subscription_label(menu_options),
            auth_type: AuthType::OAuth,
        });
    }
    if menu_options
        .iter()
        .any(|option| option.row.auth_type == AuthType::ApiKey)
    {
        choices.push(AuthTypeChoice {
            label: "Sign in with an API key".to_owned(),
            auth_type: AuthType::ApiKey,
        });
    }
    if let Some(radius) = radius {
        choices.push(AuthTypeChoice {
            label: radius_label(radius),
            auth_type: AuthType::OAuth,
        });
    }
    if choices.is_empty() {
        return LoginStep::Status("No login methods available.".to_owned());
    }
    if let Some(options) = scoped {
        if choices.len() == 1
            && let Some(option) = options.first()
        {
            return LoginStep::Direct(option.clone());
        }
    }
    let title = match scoped.and_then(|options| options.first()) {
        Some(option) => format!("Select authentication method for {}:", option.row.name),
        None => "Select authentication method:".to_owned(),
    };
    LoginStep::AuthType { title, choices }
}

/// The step after an auth-type choice: the provider picker for that flow, or the one provider's login.
#[must_use]
pub fn after_auth_type_choice(
    choice: &AuthTypeChoice,
    all_options: &[LoginOption],
    scoped: Option<&[LoginOption]>,
) -> LoginStep {
    if let Some(options) = scoped {
        if let Some(option) = options
            .iter()
            .find(|option| option.row.auth_type == choice.auth_type)
        {
            return LoginStep::Direct(option.clone());
        }
    }
    provider_step(Some(choice.auth_type), all_options, None)
}

/// `showLoginProviderSelector`: the picker for one flow, or the status an empty list has.
#[must_use]
pub fn provider_step(
    auth_type: Option<AuthType>,
    all_options: &[LoginOption],
    search: Option<String>,
) -> LoginStep {
    let providers: Vec<AuthSelectorProvider> = all_options
        .iter()
        .filter(|option| auth_type.is_none_or(|wanted| option.row.auth_type == wanted))
        .map(|option| option.row.clone())
        .collect();
    if providers.is_empty() {
        return LoginStep::Status(
            match auth_type {
                Some(AuthType::OAuth) => "No account providers available.",
                Some(AuthType::ApiKey) => "No API key providers available.",
                None => "No login providers available.",
            }
            .to_owned(),
        );
    }
    LoginStep::Providers { providers, search }
}

/// Where a successful login's credential was written, for the success line.
#[must_use]
pub fn auth_path() -> String {
    get_auth_path(&PackageInfo::defaults())
}

/// `Logged in to {name}. Credentials saved to {path}` or `Saved API key for {name}. …`.
#[must_use]
pub fn login_succeeded(provider_name: &str, auth_type: AuthType) -> String {
    let action = match auth_type {
        AuthType::OAuth => format!("Logged in to {provider_name}"),
        AuthType::ApiKey => format!("Saved API key for {provider_name}"),
    };
    format!("{action}. Credentials saved to {}", auth_path())
}

/// The failure a login reports, named per flow as the original does.
#[must_use]
pub fn login_failed(provider_name: &str, auth_type: AuthType, message: &str) -> String {
    match auth_type {
        AuthType::OAuth => format!("Failed to login to {provider_name}: {message}"),
        AuthType::ApiKey => format!("Failed to save API key for {provider_name}: {message}"),
    }
}

/// The failure a committed credential that could not be synchronized reports.
#[must_use]
pub fn login_sync_failed(provider_name: &str, auth_type: AuthType, message: &str) -> String {
    match auth_type {
        AuthType::OAuth => format!(
            "Logged in to {provider_name}, but local model state could not be synchronized: {message}"
        ),
        AuthType::ApiKey => format!(
            "Saved API key for {provider_name}, but local model state could not be synchronized: {message}"
        ),
    }
}

/// The line `/logout` shows for a row, `showOAuthSelector`'s two success messages.
#[must_use]
pub fn logout_succeeded(option: &AuthSelectorProvider) -> String {
    match option.auth_type {
        AuthType::OAuth => crate::modes::interactive::commands::login::logged_out(&option.name),
        AuthType::ApiKey => {
            crate::modes::interactive::commands::login::api_key_removed(&option.name)
        }
    }
}

/// `No stored credentials to remove. …`, the line `/logout` shows before any picker.
#[must_use]
pub fn no_stored_credentials() -> String {
    crate::modes::interactive::commands::login::NO_STORED_CREDENTIALS.to_owned()
}

/// `Could not read stored credentials: {message}`.
#[must_use]
pub fn credentials_unreadable(message: &str) -> String {
    format!("Could not read stored credentials: {message}")
}

/// `Login cancelled`, which both the original and the port's dialog use for a cancelled flow.
pub const LOGIN_CANCELLED: &str = "Login cancelled";

/// The app name a login's `LoginOptions` records.
#[must_use]
pub fn agent_name() -> String {
    DEFAULT_APP_NAME.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, name: &str, auth_type: AuthType) -> LoginOption {
        LoginOption {
            row: AuthSelectorProvider {
                id: id.to_owned(),
                name: name.to_owned(),
                auth_type,
                method_name: None,
                status: None,
                subscription: None,
            },
            login_label: None,
        }
    }

    #[test]
    fn the_top_level_menu_offers_account_then_api_key_then_radius() {
        let options = vec![
            row("anthropic", "Anthropic", AuthType::OAuth),
            row("anthropic", "Anthropic", AuthType::ApiKey),
            LoginOption {
                row: AuthSelectorProvider {
                    id: RADIUS_PROVIDER_ID.to_owned(),
                    name: "Radius".to_owned(),
                    auth_type: AuthType::OAuth,
                    method_name: None,
                    status: None,
                    subscription: None,
                },
                login_label: None,
            },
        ];
        let LoginStep::AuthType { title, choices } = auth_type_step(&options, None) else {
            panic!("expected the auth-type menu");
        };
        assert_eq!(title, "Select authentication method:");
        assert_eq!(choices[0].label, "Sign in with an account");
        assert_eq!(choices[1].label, "Sign in with an API key");
        // The Radius row carries the provider's status suffix, which is what the original concatenates
        // onto the label (`formatAuthSelectorProviderStatus`).
        assert_eq!(
            crate::ansi::strip_ansi(&choices[2].label),
            "Sign in with Radius • not configured"
        );
        assert_eq!(choices[2].auth_type, AuthType::OAuth);
    }

    #[test]
    fn a_provider_named_login_label_replaces_the_fallback() {
        let mut account = row("anthropic", "Anthropic", AuthType::OAuth);
        account.login_label = Some("Sign in with Claude".to_owned());
        let LoginStep::AuthType { choices, .. } = auth_type_step(&[account], None) else {
            panic!("expected the auth-type menu");
        };
        assert_eq!(choices[0].label, "Sign in with Claude");
    }

    #[test]
    fn a_scoped_provider_with_one_flow_starts_its_login_directly() {
        let scoped = vec![row("anthropic", "Anthropic", AuthType::OAuth)];
        let LoginStep::Direct(option) = auth_type_step(&scoped, Some(&scoped)) else {
            panic!("expected a direct login");
        };
        assert_eq!(option.row.id, "anthropic");
    }

    #[test]
    fn a_scoped_provider_with_two_flows_titles_the_menu_after_it() {
        let scoped = vec![
            row("anthropic", "Anthropic", AuthType::OAuth),
            row("anthropic", "Anthropic", AuthType::ApiKey),
        ];
        let LoginStep::AuthType { title, choices } = auth_type_step(&scoped, Some(&scoped)) else {
            panic!("expected the auth-type menu");
        };
        assert_eq!(title, "Select authentication method for Anthropic:");
        assert_eq!(choices.len(), 2);
    }

    #[test]
    fn an_empty_picker_names_the_flow_it_has_none_of() {
        assert_eq!(
            provider_step(Some(AuthType::OAuth), &[], None),
            LoginStep::Status("No account providers available.".to_owned())
        );
        assert_eq!(
            provider_step(Some(AuthType::ApiKey), &[], None),
            LoginStep::Status("No API key providers available.".to_owned())
        );
    }
}
