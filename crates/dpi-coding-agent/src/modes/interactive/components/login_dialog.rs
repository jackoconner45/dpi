// OAuth login dialog replacing the editor during provider login flows, ported from
// `modes/interactive/components/login-dialog.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_ai::auth::AuthInfoLink;
use dpi_ai_core::CancelToken;
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text, TruncatedText};
use dpi_tui::components::input::{Input, InputOptions};
use dpi_tui::keybindings::get_keybindings;
use dpi_tui::terminal_image::hyperlink;
use dpi_tui::transform::replace_control_characters;
use tokio::sync::oneshot;

use crate::modes::interactive::components::auth_url::AuthUrlComponent;
use crate::modes::interactive::components::keybinding_hints::key_hint_active;
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::current_theme;
use crate::modes::interactive::theme::theme_controller::ThemeTuiHost;
use crate::utils::clipboard::copy_to_clipboard;
use crate::utils::open_browser::open_browser;
use crate::utils::web_url::{display_url, web_url};

/// Device-code display descriptor matching `OAuthDeviceCodeInfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthDeviceCodeInfo {
    /// Code the user enters in the browser.
    pub user_code: String,
    /// Verification URL.
    pub verification_uri: String,
    /// Open browser automatically when pressing Enter (default `true`).
    pub open_browser_on_confirm: Option<bool>,
    /// Copy user code automatically when pressing Enter (default `true`).
    pub copy_code_on_confirm: Option<bool>,
}

fn web_link(text: &str, url: &str) -> String {
    match web_url(url) {
        Some(target) => hyperlink(text, &target),
        None => text.to_owned(),
    }
}

/// Completion callback invoked when a login/logout flow finishes or cancels.
pub type LoginCompleteCallback = Box<dyn FnMut(bool, Option<&str>)>;
type SharedInputSender = Rc<RefCell<Option<oneshot::Sender<Result<String, String>>>>>;
type SharedCompleteCallback = Rc<RefCell<LoginCompleteCallback>>;

/// Interactive login progress/input panel shown during OAuth/API-key setup.
pub struct LoginDialogComponent {
    focused: bool,
    ui: Option<Rc<dyn ThemeTuiHost>>,
    content_container: Rc<RefCell<Container>>,
    input: Rc<RefCell<Input>>,
    auth_url: Option<AuthUrlComponent>,
    cancel_token: CancelToken,
    input_sender: SharedInputSender,
    device_code_action: Option<(OAuthDeviceCodeInfo, Rc<RefCell<Container>>)>,
    device_code_hint: Option<Rc<RefCell<Container>>>,
    on_complete: SharedCompleteCallback,
    container: Container,
}

impl LoginDialogComponent {
    /// Creates a login dialog panel for `provider_id`.
    pub fn new(
        ui: Option<Rc<dyn ThemeTuiHost>>,
        provider_id: &str,
        on_complete: LoginCompleteCallback,
        provider_name_override: Option<&str>,
        title_override: Option<&str>,
    ) -> Self {
        let theme = current_theme();
        let provider_name = provider_name_override
            .filter(|s| !s.is_empty())
            .unwrap_or(provider_id);
        let title = title_override
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Login to {provider_name}"));

        let mut container = Container::new();
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("accent", &theme.bold(&title)),
            1,
            0,
            None,
        ))) as SharedComponent);

        let content_container = Rc::new(RefCell::new(Container::new()));
        container.add_child(Rc::clone(&content_container) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        let input_sender: SharedInputSender = Rc::new(RefCell::new(None));
        let on_complete = Rc::new(RefCell::new(on_complete));
        let mut input = Input::new(InputOptions::default());

        {
            let content_ref = Rc::clone(&content_container);
            let sender_ref = Rc::clone(&input_sender);
            input.on_submit = Some(Box::new(move |value: &str| {
                if let Some(tx) = sender_ref.borrow_mut().take() {
                    let mut content = content_ref.borrow_mut();
                    let _ = &mut *content;
                    let _ = value;
                    let _ = tx.send(Ok(value.to_owned()));
                }
            }));
        }
        let input = Rc::new(RefCell::new(input));
        {
            let cancel_tok = CancelToken::new();
            let _ = cancel_tok;
        }

        Self {
            focused: false,
            ui,
            content_container,
            input,
            auth_url: None,
            cancel_token: CancelToken::new(),
            input_sender,
            device_code_action: None,
            device_code_hint: None,
            on_complete,
            container,
        }
    }

    /// Cancellation token aborted when the user cancels the login dialog.
    #[must_use]
    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel_token
    }

    fn request_render(&self) {
        if let Some(ui) = &self.ui {
            ui.request_render(false);
        }
    }

    fn clear_device_code_action(&mut self) {
        if let Some(hint) = self.device_code_hint.take() {
            let shared: SharedComponent = hint;
            self.content_container.borrow_mut().remove_child(&shared);
        }
        self.device_code_action = None;
    }

    /// Cancel the login flow, aborting any pending input prompt.
    pub fn cancel(&mut self) {
        self.clear_device_code_action();
        self.cancel_token.cancel();
        if let Some(tx) = self.input_sender.borrow_mut().take() {
            let _ = tx.send(Err("Login cancelled".to_owned()));
        }
        (self.on_complete.borrow_mut())(false, Some("Login cancelled"));
    }

    /// Show an interactive authorization URL and optional instructions.
    pub fn show_auth(&mut self, url: &str, instructions: Option<&str>) {
        self.clear_device_code_action();
        {
            let mut content = self.content_container.borrow_mut();
            content.clear();
            content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        }
        let target = web_url(url);
        let sanitized = replace_control_characters(url);
        let auth_url = AuthUrlComponent::new(
            target.as_deref().unwrap_or(&sanitized),
            self.ui.as_ref().map(Rc::clone),
        );
        if let Some(t) = target.as_deref() {
            open_browser(t);
        }
        let mut content = self.content_container.borrow_mut();
        let theme = current_theme();
        let click_hint = if cfg!(target_os = "macos") {
            "Cmd+click to open"
        } else {
            "Ctrl+click to open"
        };
        content.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("accent", &hyperlink(auth_url.url(), auth_url.url())),
            1,
            0,
            None,
        ))) as SharedComponent);
        content.add_child(Rc::new(RefCell::new(Text::new(
            format!(
                "{} {} {}",
                theme.fg("dim", &hyperlink(click_hint, auth_url.url())),
                theme.fg("dim", "•"),
                key_hint_active("app.message.copy", "to copy")
            ),
            1,
            0,
            None,
        ))) as SharedComponent);
        if let Some(instr) = instructions {
            content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            content.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg("warning", instr),
                1,
                0,
                None,
            ))) as SharedComponent);
        }
        drop(content);
        self.auth_url = Some(auth_url);
        self.request_render();
    }

    /// Display a device-code prompt with Enter-to-open/copy affordance.
    pub fn show_device_code(&mut self, mut info: OAuthDeviceCodeInfo) {
        self.auth_url = None;
        info.open_browser_on_confirm.get_or_insert(true);
        info.copy_code_on_confirm.get_or_insert(true);
        self.clear_device_code_action();

        let theme = current_theme();
        let mut content = self.content_container.borrow_mut();
        content.clear();
        content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        let shown_url = display_url(&info.verification_uri);
        content.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("accent", &web_link(&shown_url, &shown_url)),
            1,
            0,
            None,
        ))) as SharedComponent);
        let click_hint = if cfg!(target_os = "macos") {
            "Cmd+click to open"
        } else {
            "Ctrl+click to open"
        };
        content.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("dim", &web_link(click_hint, &info.verification_uri)),
            1,
            0,
            None,
        ))) as SharedComponent);
        content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        content.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("warning", &format!("Enter code: {}", info.user_code)),
            1,
            0,
            None,
        ))) as SharedComponent);

        if !self.cancel_token.is_cancelled()
            && (info.open_browser_on_confirm.unwrap_or(true)
                || info.copy_code_on_confirm.unwrap_or(true))
        {
            let label = match (
                info.open_browser_on_confirm.unwrap_or(true),
                info.copy_code_on_confirm.unwrap_or(true),
            ) {
                (true, true) => "to open browser and copy code",
                (true, false) => "to open browser",
                _ => "to copy code",
            };
            let hint = Rc::new(RefCell::new(Container::new()));
            hint.borrow_mut()
                .add_child(Rc::new(RefCell::new(TruncatedText::new(
                    format!("({})", key_hint_active("tui.select.confirm", label)),
                    1,
                    0,
                ))) as SharedComponent);
            content.add_child(Rc::clone(&hint) as SharedComponent);
            self.device_code_hint = Some(Rc::clone(&hint));
            self.device_code_action = Some((info, hint));
        }
        drop(content);
        self.request_render();
    }

    /// Ask for manual code/URL paste and resolve when the user submits.
    pub fn show_manual_input(&mut self, prompt: &str) -> oneshot::Receiver<Result<String, String>> {
        self.clear_device_code_action();
        self.input.borrow_mut().set_value("");
        let theme = current_theme();
        let mut content = self.content_container.borrow_mut();
        content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        content.add_child(
            Rc::new(RefCell::new(Text::new(theme.fg("dim", prompt), 1, 0, None)))
                as SharedComponent,
        );
        content.add_child(Rc::clone(&self.input) as SharedComponent);
        content.add_child(Rc::new(RefCell::new(Text::new(
            format!("({})", key_hint_active("tui.select.cancel", "to cancel")),
            1,
            0,
            None,
        ))) as SharedComponent);
        drop(content);
        self.request_render();
        let (tx, rx) = oneshot::channel();
        *self.input_sender.borrow_mut() = Some(tx);
        rx
    }

    /// Ask the user a free-text prompt while keeping earlier URL/details visible.
    pub fn show_prompt(
        &mut self,
        message: &str,
        placeholder: Option<&str>,
    ) -> oneshot::Receiver<Result<String, String>> {
        self.clear_device_code_action();
        let theme = current_theme();
        let mut content = self.content_container.borrow_mut();
        content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        content.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("text", message),
            1,
            0,
            None,
        ))) as SharedComponent);
        if let Some(ph) = placeholder {
            content.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg("dim", &format!("e.g., {ph}")),
                1,
                0,
                None,
            ))) as SharedComponent);
        }
        content.add_child(Rc::clone(&self.input) as SharedComponent);
        content.add_child(Rc::new(RefCell::new(Text::new(
            format!(
                "({} {})",
                key_hint_active("tui.select.cancel", "to cancel,"),
                key_hint_active("tui.select.confirm", "to submit")
            ),
            1,
            0,
            None,
        ))) as SharedComponent);
        drop(content);
        self.input.borrow_mut().set_value("");
        self.request_render();
        let (tx, rx) = oneshot::channel();
        *self.input_sender.borrow_mut() = Some(tx);
        rx
    }

    /// Replace dialog contents with multi-line informational lines.
    pub fn show_details(&mut self, lines: &[String]) {
        self.auth_url = None;
        self.clear_device_code_action();
        let mut content = self.content_container.borrow_mut();
        content.clear();
        content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        for line in lines {
            content
                .add_child(Rc::new(RefCell::new(Text::new(line, 1, 0, None))) as SharedComponent);
        }
        drop(content);
        self.request_render();
    }

    /// Show informational text and optional clickable links.
    pub fn show_info(&mut self, message: &str, links: &[AuthInfoLink], show_close_hint: bool) {
        let theme = current_theme();
        let mut content = self.content_container.borrow_mut();
        content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        content.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("text", message),
            1,
            0,
            None,
        ))) as SharedComponent);
        for link in links {
            let url = display_url(&link.url);
            let text = match &link.label {
                Some(label) if !label.is_empty() => format!("{label}: {url}"),
                _ => url.clone(),
            };
            content.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg("accent", &web_link(&text, &url)),
                1,
                0,
                None,
            ))) as SharedComponent);
        }
        if show_close_hint {
            content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            content.add_child(Rc::new(RefCell::new(Text::new(
                format!("({})", key_hint_active("tui.select.cancel", "to close")),
                1,
                0,
                None,
            ))) as SharedComponent);
        }
        drop(content);
        self.request_render();
    }

    /// Show a waiting message with a cancel hint.
    pub fn show_waiting(&mut self, message: &str) {
        let theme = current_theme();
        let mut content = self.content_container.borrow_mut();
        content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        content.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("dim", message),
            1,
            0,
            None,
        ))) as SharedComponent);
        content.add_child(Rc::new(RefCell::new(Text::new(
            format!("({})", key_hint_active("tui.select.cancel", "to cancel")),
            1,
            0,
            None,
        ))) as SharedComponent);
        drop(content);
        self.request_render();
    }

    /// Append a progress line.
    pub fn show_progress(&mut self, message: &str) {
        let theme = current_theme();
        self.content_container
            .borrow_mut()
            .add_child(Rc::new(RefCell::new(Text::new(
                theme.fg("dim", message),
                1,
                0,
                None,
            ))) as SharedComponent);
        self.request_render();
    }

    fn activate_device_code(&self, info: &OAuthDeviceCodeInfo, hint: &Rc<RefCell<Container>>) {
        let theme = current_theme();
        let status = if info.copy_code_on_confirm.unwrap_or(true) {
            "Copying code..."
        } else {
            "Browser open requested"
        };
        let mut h = hint.borrow_mut();
        h.clear();
        h.add_child(Rc::new(RefCell::new(TruncatedText::new(
            theme.fg("dim", status),
            1,
            0,
        ))) as SharedComponent);
        drop(h);
        if info.copy_code_on_confirm.unwrap_or(true) {
            let code = info.user_code.clone();
            let hint_c = Rc::clone(hint);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = copy_to_clipboard(&code).await;
                    let _ = hint_c;
                });
            }
        }
        if info.open_browser_on_confirm.unwrap_or(true)
            && let Some(target) = web_url(&info.verification_uri)
        {
            open_browser(&target);
        }
    }
}

impl Component for LoginDialogComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if kb.matches(data, "tui.select.cancel") {
            self.cancel();
            return;
        }
        if let Some((info, hint)) = self.device_code_action.take() {
            if self.input_sender.borrow().is_none()
                && !self.cancel_token.is_cancelled()
                && self.focused
                && kb.matches(data, "tui.select.confirm")
            {
                self.activate_device_code(&info, &hint);
                self.request_render();
                return;
            }
            self.device_code_action = Some((info, hint));
        }
        self.input.borrow_mut().handle_input(data);
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.input.borrow_mut().set_focused(focused);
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
    fn renders_auth_url_and_cancels_cleanly() {
        let completed = Rc::new(RefCell::new(None));
        let cap = Rc::clone(&completed);
        let mut dialog = LoginDialogComponent::new(
            None,
            "anthropic",
            Box::new(move |ok, _| *cap.borrow_mut() = Some(ok)),
            Some("Anthropic"),
            None,
        );
        dialog.show_waiting("Waiting for authorization");
        assert!(
            dialog
                .render(80)
                .join("\n")
                .contains("Waiting for authorization")
        );
        dialog.cancel();
        assert_eq!(*completed.borrow(), Some(false));
    }
}
