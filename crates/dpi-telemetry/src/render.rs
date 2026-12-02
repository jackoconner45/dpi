// The text report of stored spans: a chronological forest, one line per span, event and link.
//
// The output is display text, so it is ported byte for byte: the indent is two spaces per depth, a
// duration is `(<ms>ms)` to the microsecond, an event is `  · <name><attrs> (+<ms>ms)`, a link is
// `  → link trace <traceId> span <spanId><attrs>`, and an error appends ` error <name>: <message>`
// (or a bare ` error`). Attribute values are JSON, keys and names are escaped.

use std::collections::HashMap;

use crate::attributes::SpanAttributes;
use crate::js;
use crate::status::SpanStatus;
use crate::store::StoredSpan;

/// `text` with every control character written as a `\uXXXX` escape.
///
/// A stored id, name or message can come from another process through a carrier, so none of them
/// reaches a terminal or a viewer raw. C0, DEL and C1 are escaped; everything else is left as is,
/// which is the original's `/[\u0000-\u001f\u007f-\u009f]/g`.
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        if crate::js::is_control(character) {
            out.push_str(&format!("\\u{:04x}", character as u32));
        } else {
            out.push(character);
        }
    }
    out
}

/// Milliseconds rounded to the microsecond, as the adapters record span times.
fn microseconds(ms: f64) -> f64 {
    js::round(ms * 1000.0) / 1000.0
}

/// ` name=<json>` for each attribute, in JavaScript property order.
fn format_attributes(attributes: &SpanAttributes) -> String {
    let mut out = String::new();
    for (name, value) in attributes.ordered() {
        out.push(' ');
        out.push_str(&escaped(name));
        out.push('=');
        out.push_str(&value.to_json());
    }
    out
}

/// Renders stored spans as a chronological forest, treating absent parents as roots.
///
/// Durations are milliseconds to the microsecond. Control characters in ids, names, attribute keys
/// and error messages are escaped; attribute values are JSON, which escapes its own.
///
/// The walk is iterative rather than recursive, so a deep trace cannot overflow the stack; the
/// original uses an explicit stack for the same reason, and its two-thousand-span test asserts it.
pub fn render_trace(spans: &[StoredSpan]) -> String {
    // Later duplicates of an id replace earlier ones, as `new Map(spans.map(...))` does.
    let mut by_id: HashMap<&str, &StoredSpan> = HashMap::new();
    let mut unique: Vec<&StoredSpan> = Vec::new();
    for span in spans {
        if by_id.insert(span.id.as_str(), span).is_none() {
            unique.push(span);
        } else {
            // Replace in place so the tree keeps the position of the first occurrence, which is the
            // order `Map` iteration gives the original.
            if let Some(slot) = unique.iter_mut().find(|candidate| candidate.id == span.id) {
                *slot = span;
            }
        }
    }

    // A stable sort by start time: equal start times keep input order, which the original relies on.
    unique.sort_by(|left, right| {
        left.started_ms
            .partial_cmp(&right.started_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut roots: Vec<&StoredSpan> = Vec::new();
    let mut children: HashMap<&str, Vec<&StoredSpan>> = HashMap::new();
    for span in &unique {
        match span.parent_id.as_deref() {
            Some(parent) if by_id.contains_key(parent) => {
                children.entry(parent).or_default().push(span);
            }
            _ => roots.push(span),
        }
    }

    let mut lines: Vec<String> = Vec::new();
    // Roots are pushed in reverse so popping them yields start order; the same trick orders each
    // node's children, because the stack only has a `pop`.
    let mut pending: Vec<(&StoredSpan, usize)> =
        roots.iter().rev().map(|span| (*span, 0)).collect();
    while let Some((span, depth)) = pending.pop() {
        let indent = "  ".repeat(depth);
        let mut error = String::new();
        if let SpanStatus::Error { error: detail } = &span.status {
            error.push_str(" error");
            if let Some(detail) = detail {
                error.push(' ');
                error.push_str(&escaped(&detail.name));
                error.push_str(": ");
                error.push_str(&escaped(&detail.message));
            }
        }
        lines.push(format!(
            "{indent}{}{} ({}ms){error}",
            escaped(&span.name),
            format_attributes(&span.attributes),
            js::number_to_string(microseconds(span.ended_ms - span.started_ms)),
        ));
        for event in &span.events {
            lines.push(format!(
                "{indent}  · {}{} (+{}ms)",
                escaped(&event.name),
                format_attributes(&event.attributes),
                js::number_to_string(microseconds(event.time_ms)),
            ));
        }
        for link in &span.links {
            lines.push(format!(
                "{indent}  → link trace {} span {}{}",
                escaped(&link.trace_id),
                escaped(&link.span_id),
                format_attributes(&link.attributes),
            ));
        }
        if let Some(descendants) = children.get(span.id.as_str()) {
            for descendant in descendants.iter().rev() {
                pending.push((descendant, depth + 1));
            }
        }
    }
    lines.join("\n")
}
