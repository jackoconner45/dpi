// Diff rendering wrapper, ported from `modes/interactive/components/diff.ts`.
//
// `core/tools/renderers/edit.rs` already carries the full `render_diff` implementation shared with
// the edit tool renderer; this module exposes the interactive component surface without duplicating it.

use crate::modes::interactive::theme::theme::Theme;

pub use crate::core::tools::renderers::edit::render_diff;

/// Options accepted by [`render_diff_with_options`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderDiffOptions {
    /// File path (unused, kept for API parity).
    pub file_path: Option<String>,
}

/// Render a diff string with line numbers, color bands, and intra-line highlights.
#[must_use]
pub fn render_diff_with_options(
    diff_text: &str,
    options: &RenderDiffOptions,
    theme: &'static Theme,
) -> String {
    render_diff(diff_text, options.file_path.as_deref(), theme)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;

    #[test]
    fn delegates_diff_rendering_without_duplication() {
        let out = render_diff_with_options(
            "-1 foo bar baz\n+1 foo qux baz",
            &RenderDiffOptions::default(),
            default_theme(),
        );
        assert!(out.contains("foo"));
        assert!(out.contains("bar"));
        assert!(out.contains("qux"));
    }
}
