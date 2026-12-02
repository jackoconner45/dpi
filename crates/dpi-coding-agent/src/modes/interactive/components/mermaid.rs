// Mermaid diagram markdown transformer, ported from
// `modes/interactive/components/mermaid.ts`.
//
// `lovely-mermaid` is an external JavaScript library without a Rust counterpart in this workspace.
// Hosts with a diagram renderer may register one via [`set_mermaid_renderer`]; without one, or when a
// rendered diagram exceeds `available_width` / produces warnings, the markdown block renders with
// inline code-span formatting cleanly.

use std::sync::{Arc, Mutex, OnceLock};

use crate::extensions::markdown::{
    MarkdownMessageType, MarkdownTransformContext, MarkdownTransformer,
};
use crate::modes::interactive::theme::theme::Theme;

/// Display mode configured by `markdown.mermaid` in settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MermaidRenderingMode {
    Off,
    #[default]
    Final,
    Streaming,
}

impl MermaidRenderingMode {
    /// Parses a settings string into a [`MermaidRenderingMode`].
    #[must_use]
    pub fn from_setting(value: &str) -> Self {
        match value {
            "off" => Self::Off,
            "streaming" => Self::Streaming,
            _ => Self::Final,
        }
    }
}

/// Output produced by a registered [`MermaidRenderer`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MermaidRenderOutput {
    /// Pre-styled lines (ANSI or plain) returned for the diagram.
    pub lines: Vec<String>,
    /// Intrinsic width in columns of the widest diagram row.
    pub width: usize,
    /// Non-fatal parser/layout warnings attached by the diagram renderer.
    pub warnings: Vec<String>,
}

/// Host-supplied Mermaid diagram renderer hook (seam for `lovely-mermaid`).
pub type MermaidRenderer =
    Arc<dyn Fn(&str, Option<&Theme>) -> Option<MermaidRenderOutput> + Send + Sync>;

static MERMAID_RENDERER: OnceLock<Mutex<Option<MermaidRenderer>>> = OnceLock::new();

fn renderer_slot() -> &'static Mutex<Option<MermaidRenderer>> {
    MERMAID_RENDERER.get_or_init(|| Mutex::new(None))
}

/// Installs or clears the global Mermaid diagram renderer hook.
pub fn set_mermaid_renderer(renderer: Option<MermaidRenderer>) {
    *renderer_slot().lock().expect("mermaid renderer lock") = renderer;
}

/// Options configuring [`create_mermaid_markdown_transformer`].
pub struct MermaidTransformerOptions {
    /// Reads the active [`MermaidRenderingMode`] setting on each transform call.
    pub get_mode: Arc<dyn Fn() -> MermaidRenderingMode + Send + Sync>,
    /// Optional theme used when styling diagram output or warning lines.
    pub theme: Option<Arc<Theme>>,
}

/// Wraps one diagram or warning line as a CommonMark code span using enough backticks.
#[must_use]
pub fn code_span(line: &str) -> String {
    let content = if line.is_empty() { "\u{00a0}" } else { line };
    let mut longest_run = 0usize;
    let mut current_run = 0usize;
    for ch in content.chars() {
        if ch == '`' {
            current_run += 1;
            longest_run = longest_run.max(current_run);
        } else {
            current_run = 0;
        }
    }
    let fence = "`".repeat(longest_run + 1);
    let padding = if content.starts_with('`') || content.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{padding}{content}{padding}{fence}")
}

/// Builds a markdown transformer that converts top-level `mermaid` fenced code blocks.
#[must_use]
pub fn create_mermaid_markdown_transformer(
    options: MermaidTransformerOptions,
) -> MarkdownTransformer {
    Arc::new(move |markdown: &str, context: &MarkdownTransformContext| {
        let mode = (options.get_mode)();
        let supported_surface = matches!(
            context.message_type,
            MarkdownMessageType::User
                | MarkdownMessageType::Assistant
                | MarkdownMessageType::Summary
        );
        if mode == MermaidRenderingMode::Off
            || !supported_surface
            || (context.is_streaming && mode != MermaidRenderingMode::Streaming)
        {
            return markdown.to_owned();
        }

        let Some(renderer) = renderer_slot()
            .lock()
            .expect("mermaid renderer lock")
            .clone()
        else {
            return markdown.to_owned();
        };

        transform_mermaid_fences(markdown, context, options.theme.as_deref(), &renderer)
    })
}

fn transform_mermaid_fences(
    markdown: &str,
    context: &MarkdownTransformContext,
    theme: Option<&Theme>,
    renderer: &MermaidRenderer,
) -> String {
    let mut out = String::with_capacity(markdown.len());
    let lines: Vec<&str> = markdown.split_inclusive('\n').collect();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some((fence_char, fence_len, info)) = parse_fence_open(trimmed) {
            let lang = info.split_whitespace().next().unwrap_or("");
            if lang.eq_ignore_ascii_case("mermaid") {
                let mut body = String::new();
                let mut raw_block = String::from(line);
                let mut closed = false;
                let mut j = i + 1;
                while j < lines.len() {
                    let next_line = lines[j];
                    raw_block.push_str(next_line);
                    let next_trimmed = next_line.trim_end_matches(['\r', '\n']);
                    if is_fence_close(next_trimmed, fence_char, fence_len) {
                        closed = true;
                        j += 1;
                        break;
                    }
                    body.push_str(next_line);
                    j += 1;
                }
                if closed && let Some(art) = renderer(body.trim_end_matches(['\r', '\n']), theme) {
                    let with_warning = |warning: &str| -> String {
                        let styled = theme
                            .map(|t| t.fg("warning", warning))
                            .unwrap_or_else(|| warning.to_owned());
                        format!("{raw_block}\n{}  \n", code_span(&styled))
                    };
                    if !context.is_streaming && !art.warnings.is_empty() {
                        let suffix = if art.warnings.len() > 1 {
                            format!(" (+{} more)", art.warnings.len() - 1)
                        } else {
                            String::new()
                        };
                        out.push_str(&with_warning(&format!(
                            "Mermaid diagram not rendered: {}{suffix}",
                            art.warnings[0]
                        )));
                    } else if art.width > context.available_width {
                        if context.is_streaming {
                            out.push_str(&raw_block);
                        } else {
                            out.push_str(&with_warning(&format!(
                                "Mermaid diagram not rendered: needs {} columns, {} available",
                                art.width, context.available_width
                            )));
                        }
                    } else {
                        let spanned = art
                            .lines
                            .iter()
                            .map(|row| code_span(row))
                            .collect::<Vec<_>>()
                            .join("  \n");
                        out.push_str(&format!("{spanned}\n"));
                    }
                    i = j;
                    continue;
                }
            }
        }
        out.push_str(line);
        i += 1;
    }
    out
}

fn parse_fence_open(line: &str) -> Option<(char, usize, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let fence_char = trimmed.chars().next()?;
    if fence_char != '`' && fence_char != '~' {
        return None;
    }
    let fence_len = trimmed.chars().take_while(|c| *c == fence_char).count();
    if fence_len < 3 {
        return None;
    }
    let rest = trimmed[fence_char.len_utf8() * fence_len..].trim();
    if fence_char == '`' && rest.contains('`') {
        return None;
    }
    Some((fence_char, fence_len, rest))
}

fn is_fence_close(line: &str, fence_char: char, min_len: usize) -> bool {
    let trimmed = line.trim();
    let count = trimmed.chars().take_while(|c| *c == fence_char).count();
    count >= min_len && count == trimmed.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_span_handles_embedded_backticks_and_empty_rows() {
        assert_eq!(code_span(""), "`\u{00a0}`");
        assert_eq!(code_span("a `b` c"), "``a `b` c``");
        assert_eq!(code_span("`edge`"), "`` `edge` ``");
    }

    #[test]
    fn mermaid_transformer_renders_and_enforces_width_warnings() {
        let renderer: MermaidRenderer = Arc::new(|src, _| {
            Some(MermaidRenderOutput {
                lines: vec![format!("[diagram: {src}]")],
                width: 40,
                warnings: Vec::new(),
            })
        });
        set_mermaid_renderer(Some(renderer));

        let transformer = create_mermaid_markdown_transformer(MermaidTransformerOptions {
            get_mode: Arc::new(|| MermaidRenderingMode::Final),
            theme: None,
        });

        let md = "Before\n```mermaid\nA-->B\n```\nAfter";
        let wide = transformer(
            md,
            &MarkdownTransformContext {
                message_type: MarkdownMessageType::Assistant,
                is_streaming: false,
                available_width: 80,
                message_id: None,
                timestamp: None,
            },
        );
        assert!(wide.contains("`[diagram: A-->B]`"));

        let narrow = transformer(
            md,
            &MarkdownTransformContext {
                message_type: MarkdownMessageType::Assistant,
                is_streaming: false,
                available_width: 20,
                message_id: None,
                timestamp: None,
            },
        );
        assert!(narrow.contains("Mermaid diagram not rendered: needs 40 columns, 20 available"));
        set_mermaid_renderer(None);
    }
}
