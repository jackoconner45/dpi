// CLI `--list-models` formatter with optional fuzzy filtering, ported from `cli/list-models.ts`.
//
// Two of the original's details are JavaScript's rather than the table's, and both are reproduced
// because a name outside ASCII exposes them: the sort is `localeCompare` (ICU root collation, which
// `dpi_tui::autocomplete::locale_compare` already ports), and the columns are padded to
// `String.prototype.length`, which counts UTF-16 code units.

use std::cmp::Ordering;

use dpi_ai_core::{JsNumber, Model, ModelInputModality};
use dpi_tui::autocomplete::locale_compare;
use dpi_tui::fuzzy::fuzzy_filter;

use crate::core::auth_guidance::format_no_models_available_message;
use crate::core::model_runtime::ModelRuntime;

/// Formats a token count concisely (`200000 -> "200K"`, `1000000 -> "1M"`).
///
/// The sub-thousand branch is the original's `count.toString()`, so a fractional window keeps its
/// fraction instead of being rounded; [`JsNumber`]'s `Display` is that conversion.
#[must_use]
pub fn format_token_count(count: f64) -> String {
    if count >= 1_000_000.0 {
        let millions = count / 1_000_000.0;
        if (millions.fract()).abs() < f64::EPSILON {
            format!("{millions:.0}M")
        } else {
            format!("{millions:.1}M")
        }
    } else if count >= 1_000.0 {
        let thousands = count / 1_000.0;
        if (thousands.fract()).abs() < f64::EPSILON {
            format!("{thousands:.0}K")
        } else {
            format!("{thousands:.1}K")
        }
    } else {
        JsNumber::new(count).to_string()
    }
}

/// A string's length as the original measures it: `String.prototype.length` counts UTF-16 code units,
/// so an astral character is two and `str::chars` would be one short.
fn js_length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `text.padEnd(width)`: pad by code units, which is why this is not `format!("{:<width$}")` (that
/// pads by `char`).
fn pad_end(text: &str, width: usize) -> String {
    let length = js_length(text);
    if length >= width {
        return text.to_owned();
    }
    let mut padded = String::with_capacity(text.len() + (width - length));
    padded.push_str(text);
    for _ in length..width {
        padded.push(' ');
    }
    padded
}

/// Formats the table of available models for stdout, optionally fuzzy-filtered by `search_pattern`.
#[must_use]
pub fn format_models_table(
    models: &[Model],
    search_pattern: Option<&str>,
    docs_dir: &str,
) -> String {
    if models.is_empty() {
        return format_no_models_available_message(docs_dir);
    }

    let mut filtered = match search_pattern {
        Some(pattern) if !pattern.is_empty() => fuzzy_filter(models.to_vec(), pattern, |m| {
            format!("{} {}", m.provider.as_str(), m.id)
        }),
        _ => models.to_vec(),
    };

    if filtered.is_empty() {
        let pattern = search_pattern.unwrap_or("");
        return format!("No models matching \"{pattern}\"");
    }

    filtered.sort_by(
        |a, b| match locale_compare(a.provider.as_str(), b.provider.as_str()) {
            Ordering::Equal => locale_compare(&a.id, &b.id),
            other => other,
        },
    );

    struct Row {
        provider: String,
        model: String,
        context: String,
        max_out: String,
        thinking: &'static str,
        images: &'static str,
    }

    let rows: Vec<Row> = filtered
        .into_iter()
        .map(|m| Row {
            provider: m.provider.as_str().to_owned(),
            model: m.id,
            context: format_token_count(m.context_window.get()),
            max_out: format_token_count(m.max_tokens.get()),
            thinking: if m.reasoning { "yes" } else { "no" },
            images: if m.input.contains(&ModelInputModality::Image) {
                "yes"
            } else {
                "no"
            },
        })
        .collect();

    let mut w_provider = "provider".len();
    let mut w_model = "model".len();
    let mut w_context = "context".len();
    let mut w_max_out = "max-out".len();
    let mut w_thinking = "thinking".len();
    let mut w_images = "images".len();

    for row in &rows {
        w_provider = w_provider.max(js_length(&row.provider));
        w_model = w_model.max(js_length(&row.model));
        w_context = w_context.max(js_length(&row.context));
        w_max_out = w_max_out.max(js_length(&row.max_out));
        w_thinking = w_thinking.max(js_length(row.thinking));
        w_images = w_images.max(js_length(row.images));
    }

    let line = |provider: &str,
                model: &str,
                context: &str,
                max_out: &str,
                thinking: &str,
                images: &str| {
        [
            pad_end(provider, w_provider),
            pad_end(model, w_model),
            pad_end(context, w_context),
            pad_end(max_out, w_max_out),
            pad_end(thinking, w_thinking),
            pad_end(images, w_images),
        ]
        .join("  ")
    };

    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(line(
        "provider", "model", "context", "max-out", "thinking", "images",
    ));
    for row in rows {
        lines.push(line(
            &row.provider,
            &row.model,
            &row.context,
            &row.max_out,
            row.thinking,
            row.images,
        ));
    }
    lines.join("\n")
}

/// Lists available models from `model_runtime` onto stdout, matching `--list-models`.
pub async fn list_models(
    model_runtime: &ModelRuntime,
    search_pattern: Option<&str>,
    docs_dir: &str,
) {
    let models = model_runtime.get_available(None).await;
    println!("{}", format_models_table(&models, search_pattern, docs_dir));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_token_counts_with_k_and_m_suffixes() {
        assert_eq!(format_token_count(200_000.0), "200K");
        assert_eq!(format_token_count(1_000_000.0), "1M");
        assert_eq!(format_token_count(128_500.0), "128.5K");
        assert_eq!(format_token_count(512.0), "512");
    }

    #[test]
    fn renders_empty_and_populated_model_tables() {
        let empty = format_models_table(&[], None, "/pkg/docs");
        assert!(empty.contains("No models available."));

        let m = Model {
            id: "claude-sonnet-4".to_owned(),
            provider: "anthropic".into(),
            context_window: dpi_ai_core::JsNumber::new(200_000.0),
            max_tokens: dpi_ai_core::JsNumber::new(64_000.0),
            reasoning: true,
            input: vec![ModelInputModality::Text, ModelInputModality::Image],
            ..Model::default()
        };
        let table = format_models_table(&[m], Some("sonnet"), "/pkg/docs");
        assert!(table.contains("anthropic"));
        assert!(table.contains("200K"));
        assert!(table.contains("64K"));
        assert!(table.contains("yes"));
    }
}
