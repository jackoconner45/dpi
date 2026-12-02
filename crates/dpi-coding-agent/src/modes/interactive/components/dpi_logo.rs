// The product's logo, as the startup screen draws it.
//
// Ported from `pi-logo.ts`.

use dpi_tui::colors::{background_ansi, foreground_ansi, rgb_color};
use dpi_tui::component::Component;
use dpi_tui::terminal::is_apple_terminal_session;

use crate::modes::interactive::theme::theme::{Theme, current_theme};

const RESET: &str = "\x1b[0m";

/// The 4-cell, 2-line half-block dpi logo.
#[must_use]
pub fn dpi_logo_lines() -> [String; 2] {
    let mode = current_theme().color_mode();
    let coral = rgb_color(228.0, 138.0, 122.0).expect("constant coral RGB");
    let blue = rgb_color(79.0, 142.0, 179.0).expect("constant blue RGB");
    let yellow = rgb_color(234.0, 182.0, 93.0).expect("constant yellow RGB");
    let top = format!(
        "{}{}▀{RESET}{}▀█{RESET} ",
        foreground_ansi(coral, mode),
        background_ansi(blue, mode),
        foreground_ansi(coral, mode),
    );
    let bottom = format!(
        "{}█▀{RESET} {}█{RESET}",
        foreground_ansi(blue, mode),
        foreground_ansi(yellow, mode),
    );
    [top, bottom]
}

/// Whether the current terminal draws half-block characters cleanly without row gaps.
#[must_use]
pub fn supports_dpi_logo() -> bool {
    let term_program = std::env::var("TERM_PROGRAM").ok();
    let platform = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "linux"
    };
    !is_apple_terminal_session(platform, term_program.as_deref())
}

/// Styled `"dpi"` wordmark fallback for Apple Terminal.
#[must_use]
pub fn dpi_wordmark() -> String {
    let mode = current_theme().color_mode();
    let coral = rgb_color(228.0, 138.0, 122.0).expect("constant coral RGB");
    let yellow = rgb_color(234.0, 182.0, 93.0).expect("constant yellow RGB");
    format!(
        "{}P{RESET}{}i{RESET}",
        foreground_ansi(coral, mode),
        foreground_ansi(yellow, mode),
    )
}

/// The product's logo, as the startup screen draws it.
pub struct DpiLogo {
    theme: &'static Theme,
}

impl DpiLogo {
    /// A logo in `theme`.
    #[must_use]
    pub fn new(theme: &'static Theme) -> Self {
        Self { theme }
    }
}

impl Component for DpiLogo {
    fn render(&self, _width: usize) -> Vec<String> {
        // The original's wordmark: one line of the product name, in the accent colour.
        vec![self.theme.fg("accent", "dpi")]
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;

    #[test]
    fn the_logo_renders_one_styled_line() {
        let logo = DpiLogo::new(default_theme());
        let lines = logo.render(20);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("dpi"), "got {lines:?}");
    }
}
