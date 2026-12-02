// Project trust context bridging CLI startup UI dialogs with `core/project-trust.ts`,
// ported from `cli/project-trust.ts`.

use dpi_tui::program_status::BlockedKind;

use crate::cli::startup_ui::{show_startup_input, show_startup_selector};
use crate::core::project_trust::AppMode;
use crate::settings_manager::SettingsManager;

/// Interactive/non-interactive prompt bridge used when resolving project trust on startup.
pub struct CliProjectTrustUi<'a> {
    pub cwd: &'a str,
    pub mode: AppMode,
    pub has_ui: bool,
    pub settings_manager: &'a SettingsManager,
    pub agent_dir: &'a str,
}

impl CliProjectTrustUi<'_> {
    /// Mode string exposed to extensions (`"tui"` for interactive mode).
    #[must_use]
    pub fn extension_mode(&self) -> &'static str {
        match self.mode {
            AppMode::Interactive => "tui",
            other => other.as_str(),
        }
    }

    /// Shows a startup choice dialog when running interactively with UI enabled.
    #[must_use]
    pub fn select(
        &self,
        title: &str,
        options: &[String],
        blocked_kind: Option<BlockedKind>,
    ) -> Option<String> {
        if !self.has_ui || self.mode != AppMode::Interactive {
            return None;
        }
        let pairs: Vec<(String, String)> = options
            .iter()
            .map(|opt| (opt.clone(), opt.clone()))
            .collect();
        show_startup_selector(
            self.settings_manager,
            self.cwd,
            self.agent_dir,
            title,
            &pairs,
            blocked_kind.unwrap_or(BlockedKind::Question),
        )
    }

    /// Shows a Yes/No startup confirmation dialog when running interactively with UI enabled.
    #[must_use]
    pub fn confirm(&self, title: &str, message: &str, blocked_kind: Option<BlockedKind>) -> bool {
        if !self.has_ui || self.mode != AppMode::Interactive {
            return false;
        }
        let prompt = format!("{title}\n{message}");
        let options = vec![("Yes".to_owned(), true), ("No".to_owned(), false)];
        show_startup_selector(
            self.settings_manager,
            self.cwd,
            self.agent_dir,
            &prompt,
            &options,
            blocked_kind.unwrap_or(BlockedKind::Permission),
        )
        .unwrap_or(false)
    }

    /// Shows a startup text input prompt when running interactively with UI enabled.
    #[must_use]
    pub fn input(
        &self,
        title: &str,
        placeholder: Option<&str>,
        blocked_kind: Option<BlockedKind>,
    ) -> Option<String> {
        if !self.has_ui || self.mode != AppMode::Interactive {
            return None;
        }
        show_startup_input(
            self.settings_manager,
            self.cwd,
            self.agent_dir,
            title,
            placeholder,
            blocked_kind.unwrap_or(BlockedKind::Question),
        )
    }

    /// Prints non-interactive trust notices to stderr.
    pub fn notify(&self, message: &str) {
        if self.mode != AppMode::Interactive {
            eprintln!("{message}");
        }
    }
}
