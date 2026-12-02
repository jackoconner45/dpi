// The size limit of the model-facing text of MCP results, ported from `output-limit.ts`.
//
// Longer text keeps its start and end with the middle cut out, like Codex does. The interesting
// part is that the limit is in *bytes* while the cut has to land on character boundaries, so the
// byte window is adjusted outward from the middle: the head shrinks until it starts a character and
// the tail grows until it starts one. Every count in the warning line (bytes, lines, characters
// removed) comes from the same buffer, so the numbers agree with the text they describe.

use crate::error::McpError;
use crate::protocol::content::LlmContent;

/// Model-facing text of an MCP result beyond this is cut in the middle.
pub const MCP_OUTPUT_MAX_BYTES: usize = 20 * 1024;

/// Saves data the model cannot get in full, such as the full text of a truncated result, and returns
/// where it was saved (a path the model can read). `extension` includes the dot, for example
/// `.txt`. Async because a real saver writes a file; the path it returns is what the model is told.
#[async_trait::async_trait]
pub trait McpOutputSaver: Send + Sync {
    async fn save(&self, data: SavedData<'_>, extension: &str) -> Result<String, McpError>;
}

/// The content to save: text, or bytes for a binary resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavedData<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
}

impl<'a> SavedData<'a> {
    /// The data as bytes, which is what a saver writes.
    pub fn as_bytes(&self) -> &'a [u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Bytes(bytes) => bytes,
        }
    }
}

/// Model-facing content within the limit, and where the full text went when it was saved.
#[derive(Clone, Debug, PartialEq)]
pub struct LimitedMcpContent {
    pub content: Vec<LlmContent>,
    pub full_output_path: Option<String>,
}

/// Text cut in the middle, with the size of the whole text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MiddleTruncation {
    /// The start and the end of the text with a `…N chars truncated…` marker between them.
    pub content: String,
    pub total_bytes: usize,
    pub total_lines: usize,
}

/// Keep the start and the end of `text`, half of `max_bytes` each, and replace the middle with a
/// `…N chars truncated…` marker. Cuts only at character boundaries. `None` when `text` fits.
pub fn truncate_middle(text: &str, max_bytes: usize) -> Option<MiddleTruncation> {
    let bytes = text.as_bytes();
    if bytes.len() <= max_bytes {
        return None;
    }
    // Continuation bytes (10xxxxxx) are not character starts.
    let is_boundary = |index: usize| index >= bytes.len() || (bytes[index] & 0xc0) != 0x80;

    let half = max_bytes / 2;
    let mut head_end = half;
    while head_end > 0 && !is_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = bytes.len() - (max_bytes - half);
    while tail_start < bytes.len() && !is_boundary(tail_start) {
        tail_start += 1;
    }
    // Both offsets are character starts, so the slices are valid UTF-8.
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    let removed_chars = text[head_end..tail_start].chars().count();
    // A final newline ends the last line instead of starting another.
    let lines = text.split('\n').count() - usize::from(text.ends_with('\n'));
    Some(MiddleTruncation {
        content: format!("{head}…{removed_chars} chars truncated…{tail}"),
        total_bytes: bytes.len(),
        total_lines: lines,
    })
}

/// Keep model-facing text within [`MCP_OUTPUT_MAX_BYTES`].
///
/// Longer text becomes one text block in Codex's truncation format, followed by the path of the
/// file with the full text when a saver is given; images follow it. Content within the limit is
/// returned as it was given. `save` is called only when the text overflows, with the joined text of
/// every text block.
pub async fn limit_mcp_content(
    content: &[LlmContent],
    save: Option<&dyn McpOutputSaver>,
) -> LimitedMcpContent {
    let combined = content
        .iter()
        .filter_map(LlmContent::as_text)
        .collect::<Vec<_>>()
        .join("\n");
    let Some(truncation) = truncate_middle(&combined, MCP_OUTPUT_MAX_BYTES) else {
        return LimitedMcpContent {
            content: content.to_vec(),
            full_output_path: None,
        };
    };
    let mut full_output_path = None;
    let mut where_text = String::new();
    if let Some(saver) = save {
        match saver.save(SavedData::Text(&combined), ".txt").await {
            Ok(path) => {
                where_text = format!("\n\n[Full output: {path} (read it with offset/limit)]");
                full_output_path = Some(path);
            }
            Err(error) => {
                where_text = format!("\n\n[Could not save the full output: {error}]");
            }
        }
    }
    // `Math.ceil(totalBytes / 4)`: integer division, rounding up.
    let tokens = truncation.total_bytes.div_ceil(4);
    let text = format!(
        "Warning: truncated output (original token count: {tokens})\nTotal output lines: {}\n\n{}{}",
        truncation.total_lines, truncation.content, where_text
    );
    let mut limited = vec![LlmContent::text(text)];
    limited.extend(
        content
            .iter()
            .filter(|block| matches!(block, LlmContent::Image { .. }))
            .cloned(),
    );
    LimitedMcpContent {
        content: limited,
        full_output_path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_at_the_limit_is_not_truncated() {
        let text = "x".repeat(MCP_OUTPUT_MAX_BYTES);
        assert_eq!(truncate_middle(&text, MCP_OUTPUT_MAX_BYTES), None);
    }

    #[test]
    fn one_byte_over_the_limit_keeps_half_each_side() {
        let text = format!("{}y", "x".repeat(MCP_OUTPUT_MAX_BYTES));
        let truncation = truncate_middle(&text, MCP_OUTPUT_MAX_BYTES).expect("truncated");
        assert_eq!(truncation.total_bytes, MCP_OUTPUT_MAX_BYTES + 1);
        // Half of the window is the head; the tail takes the rest, so the cut removes `max - kept`
        // bytes and lands one byte into the tail because the window is odd.
        let (head, rest) = truncation.content.split_once('\u{2026}').expect("marker");
        assert_eq!(head.len(), MCP_OUTPUT_MAX_BYTES / 2);
        assert!(rest.starts_with("1 chars truncated"));
        assert!(truncation.content.ends_with('y'));
    }

    #[test]
    fn multi_byte_text_is_cut_only_at_character_starts() {
        let text = format!("a{}end", "é".repeat(20_000));
        let truncation = truncate_middle(&text, MCP_OUTPUT_MAX_BYTES).expect("truncated");
        assert!(!truncation.content.contains('\u{fffd}'));
        assert!(truncation.content.ends_with("end"));
    }

    #[test]
    fn line_count_ignores_a_trailing_newline() {
        let text = format!("{}\n", "x".repeat(MCP_OUTPUT_MAX_BYTES));
        let truncation = truncate_middle(&text, MCP_OUTPUT_MAX_BYTES).expect("truncated");
        assert_eq!(truncation.total_lines, 1);
    }
}
