// Auth provider login/logout selector with partner brand styling, ported from
// `modes/interactive/components/oauth-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::time::Instant;

use dpi_ai::auth::{AuthCheckType, AuthType};
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, TruncatedText};
use dpi_tui::components::input::{Input, InputOptions};
use dpi_tui::fuzzy::fuzzy_filter;
use dpi_tui::keybindings::{get_keybindings, get_select_page_index};

use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::components::provider_brand::provider_brand_style;
use crate::modes::interactive::theme::theme::current_theme;
use crate::preferred_providers::is_preferred_provider;

const MAX_VISIBLE: usize = 8;

/// Auth selector mode (`/login` vs `/logout`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthSelectorMode {
    Login,
    Logout,
}

/// Configured/unresolved auth state displayed for a provider option.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthSelectorStatus {
    Configured {
        kind: AuthCheckType,
        source: Option<String>,
    },
    Unresolved,
}

/// Provider row rendered inside [`OAuthSelectorComponent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthSelectorProvider {
    /// Provider id.
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Flow type (`ApiKey` or `OAuth`).
    pub auth_type: AuthType,
    /// Optional auth method name included in search.
    pub method_name: Option<String>,
    /// Current credential status.
    pub status: Option<AuthSelectorStatus>,
    /// `Some(false)` labels as `account`, otherwise `subscription`.
    pub subscription: Option<bool>,
}

/// Format an [`AuthType`] label cleanly (`"API key"`, `"account"`, or `"subscription"`).
#[must_use]
pub fn format_auth_selector_provider_type(
    auth_type: AuthType,
    subscription: Option<bool>,
) -> &'static str {
    match auth_type {
        AuthType::ApiKey => "API key",
        AuthType::OAuth => {
            if subscription == Some(false) {
                "account"
            } else {
                "subscription"
            }
        }
    }
}

fn is_env_var_list(source: &str) -> bool {
    source.split(", ").all(|part| {
        !part.is_empty()
            && part.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
            && part
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    })
}

/// Format themed credential status suffix for a provider row.
#[must_use]
pub fn format_auth_selector_provider_status(provider: &AuthSelectorProvider) -> String {
    let theme = current_theme();
    let Some(status) = &provider.status else {
        return theme.fg("muted", " • not configured");
    };
    match status {
        AuthSelectorStatus::Unresolved => format!(
            "{}{}",
            theme.fg("muted", " • "),
            theme.fg("error", "stored key did not resolve")
        ),
        AuthSelectorStatus::Configured { kind, source } => {
            let matches_flow = matches!(
                (kind, provider.auth_type),
                (AuthCheckType::ApiKey, AuthType::ApiKey) | (AuthCheckType::OAuth, AuthType::OAuth)
            );
            if !matches_flow {
                let kind_as_auth = match kind {
                    AuthCheckType::ApiKey => AuthType::ApiKey,
                    AuthCheckType::OAuth => AuthType::OAuth,
                };
                let label = format!(
                    "{} configured",
                    format_auth_selector_provider_type(kind_as_auth, provider.subscription)
                );
                return format!(
                    "{}{}",
                    theme.fg("muted", " • "),
                    theme.fg("warning", &label)
                );
            }
            match source.as_deref() {
                None | Some("OAuth" | "stored credential") => theme.fg("success", " ✓ configured"),
                Some(src) => {
                    let display = if is_env_var_list(src) {
                        format!("env: {src}")
                    } else {
                        src.to_owned()
                    };
                    theme.fg("success", &format!(" ✓ {display}"))
                }
            }
        }
    }
}

/// Searchable provider selector for `/login` and `/logout`.
/// Selection callback invoked when an auth provider is chosen.
pub type OAuthSelectCallback = Box<dyn FnMut(&str, AuthType)>;
type SharedOAuthSelectCallback = Rc<RefCell<OAuthSelectCallback>>;

pub struct OAuthSelectorComponent {
    focused: bool,
    search_input: Rc<RefCell<Input>>,
    list_container: Rc<RefCell<Container>>,
    all_providers: Vec<AuthSelectorProvider>,
    filtered_providers: Vec<AuthSelectorProvider>,
    selected_index: usize,
    mode: AuthSelectorMode,
    on_select: SharedOAuthSelectCallback,
    on_cancel: Box<dyn FnMut()>,
    show_auth_type_labels: bool,
    animation_start: Instant,
    container: Container,
}

impl OAuthSelectorComponent {
    /// Creates an auth provider selector pre-filtered by optional query.
    pub fn new(
        mode: AuthSelectorMode,
        providers: Vec<AuthSelectorProvider>,
        on_select: OAuthSelectCallback,
        on_cancel: Box<dyn FnMut()>,
        initial_search_input: Option<&str>,
    ) -> Self {
        let theme = current_theme();
        let show_auth_type_labels = providers
            .iter()
            .map(|p| p.auth_type as u8)
            .collect::<BTreeSet<_>>()
            .len()
            > 1;

        let mut container = Container::new();
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        let title = match mode {
            AuthSelectorMode::Login => "Select provider to configure:",
            AuthSelectorMode::Logout => "Select provider to logout:",
        };
        container.add_child(Rc::new(RefCell::new(TruncatedText::new(
            theme.fg("accent", &theme.bold(title)),
            1,
            0,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let mut search_input = Input::new(InputOptions::default());
        if let Some(initial) = initial_search_input {
            search_input.set_value(initial);
        }
        let search_input = Rc::new(RefCell::new(search_input));
        container.add_child(Rc::clone(&search_input) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let list_container = Rc::new(RefCell::new(Container::new()));
        container.add_child(Rc::clone(&list_container) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        let on_select = Rc::new(RefCell::new(on_select));
        let mut comp = Self {
            focused: false,
            search_input,
            list_container,
            filtered_providers: providers.clone(),
            all_providers: providers,
            selected_index: 0,
            mode,
            on_select,
            on_cancel,
            show_auth_type_labels,
            animation_start: Instant::now(),
            container,
        };
        comp.filter_providers(initial_search_input.unwrap_or(""));
        comp
    }

    /// Whether the currently selected row uses an animated partner brand style.
    #[must_use]
    pub fn has_selected_animation(&self) -> bool {
        self.filtered_providers
            .get(self.selected_index)
            .and_then(|p| provider_brand_style(&p.id))
            .is_some()
    }

    /// Rebuild list contents (call on animation ticks when `has_selected_animation()`).
    pub fn update_list(&self) {
        let mut list = self.list_container.borrow_mut();
        list.clear();
        let theme = current_theme();
        let max_start = self.filtered_providers.len().saturating_sub(MAX_VISIBLE);
        let start_index = self
            .selected_index
            .saturating_sub(MAX_VISIBLE / 2)
            .min(max_start);
        let end_index = (start_index + MAX_VISIBLE).min(self.filtered_providers.len());

        let elapsed = self.animation_start.elapsed().as_secs_f64() * 1000.0;
        for i in start_index..end_index {
            let provider = &self.filtered_providers[i];
            let selected = i == self.selected_index;
            let status_indicator = format_auth_selector_provider_status(provider);
            let partner_marker = if is_preferred_provider(&provider.id) {
                theme.fg("muted", " ✦")
            } else {
                String::new()
            };
            let auth_label = if self.show_auth_type_labels {
                theme.fg(
                    "muted",
                    &format!(
                        " [{}]",
                        format_auth_selector_provider_type(
                            provider.auth_type,
                            provider.subscription
                        )
                    ),
                )
            } else {
                String::new()
            };
            let line = if selected {
                let prefix = theme.fg("accent", "→ ");
                let name = if let Some(brand) = provider_brand_style(&provider.id) {
                    brand(&provider.name, elapsed, &theme)
                } else {
                    theme.fg("accent", &provider.name)
                };
                format!("{prefix}{name}{partner_marker}{auth_label}{status_indicator}")
            } else {
                format!(
                    "  {}{partner_marker}{auth_label}{status_indicator}",
                    theme.fg("text", &provider.name)
                )
            };
            list.add_child(Rc::new(RefCell::new(TruncatedText::new(line, 1, 0))) as SharedComponent);
        }

        if start_index > 0 || end_index < self.filtered_providers.len() {
            list.add_child(Rc::new(RefCell::new(TruncatedText::new(
                theme.fg(
                    "muted",
                    &format!(
                        "  ({}/{})",
                        self.selected_index + 1,
                        self.filtered_providers.len()
                    ),
                ),
                1,
                0,
            ))) as SharedComponent);
        }

        if self.filtered_providers.is_empty() {
            let msg = if self.all_providers.is_empty() {
                match self.mode {
                    AuthSelectorMode::Login => "No providers available",
                    AuthSelectorMode::Logout => "No providers logged in. Use /login first.",
                }
            } else {
                "No matching providers"
            };
            list.add_child(Rc::new(RefCell::new(TruncatedText::new(
                theme.fg("muted", &format!("  {msg}")),
                1,
                0,
            ))) as SharedComponent);
        }
    }

    fn filter_providers(&mut self, query: &str) {
        self.filtered_providers = if query.is_empty() {
            self.all_providers.clone()
        } else {
            fuzzy_filter(self.all_providers.clone(), query, |p| {
                format!(
                    "{} {} {} {}",
                    p.name,
                    p.id,
                    p.auth_type.as_str(),
                    p.method_name.as_deref().unwrap_or("")
                )
            })
        };
        self.selected_index = if query.is_empty() {
            self.selected_index
                .min(self.filtered_providers.len().saturating_sub(1))
        } else {
            0
        };
        self.update_list();
    }
}

impl Component for OAuthSelectorComponent {
    fn render(&self, width: usize) -> Vec<String> {
        if self.has_selected_animation() {
            self.update_list();
        }
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if kb.matches(data, "tui.select.up") {
            if self.filtered_providers.is_empty() {
                return;
            }
            self.selected_index = self.selected_index.saturating_sub(1);
            self.update_list();
        } else if kb.matches(data, "tui.select.down") {
            if self.filtered_providers.is_empty() {
                return;
            }
            self.selected_index = (self.selected_index + 1).min(self.filtered_providers.len() - 1);
            self.update_list();
        } else if let Some(page_index) = get_select_page_index(
            kb.as_ref(),
            data,
            self.selected_index,
            self.filtered_providers.len(),
            MAX_VISIBLE,
        ) {
            if !self.filtered_providers.is_empty() {
                self.selected_index = page_index;
                self.update_list();
            }
        } else if kb.matches(data, "tui.select.confirm") {
            if let Some(selected) = self.filtered_providers.get(self.selected_index) {
                (self.on_select.borrow_mut())(&selected.id, selected.auth_type);
            }
        } else if kb.matches(data, "tui.select.cancel") {
            (self.on_cancel)();
        } else {
            let prev = self.search_input.borrow().value().to_owned();
            self.search_input.borrow_mut().handle_input(data);
            let next = self.search_input.borrow().value().to_owned();
            if next != prev {
                self.filter_providers(&next);
            }
        }
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.search_input.borrow_mut().set_focused(focused);
    }

    fn invalidate(&mut self) {
        self.container.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_providers_by_query_and_confirms() {
        let picked = Rc::new(RefCell::new(None));
        let cap = Rc::clone(&picked);
        let mut comp = OAuthSelectorComponent::new(
            AuthSelectorMode::Login,
            vec![
                AuthSelectorProvider {
                    id: "anthropic".to_owned(),
                    name: "Anthropic".to_owned(),
                    auth_type: AuthType::ApiKey,
                    method_name: None,
                    status: None,
                    subscription: None,
                },
                AuthSelectorProvider {
                    id: "openrouter".to_owned(),
                    name: "OpenRouter".to_owned(),
                    auth_type: AuthType::ApiKey,
                    method_name: None,
                    status: None,
                    subscription: None,
                },
            ],
            Box::new(move |id, auth| *cap.borrow_mut() = Some((id.to_owned(), auth))),
            Box::new(|| {}),
            None,
        );
        comp.handle_input("r");
        comp.handle_input("o");
        comp.handle_input("u");
        comp.handle_input("\r");
        assert_eq!(
            *picked.borrow(),
            Some(("openrouter".to_owned(), AuthType::ApiKey))
        );
    }
}
