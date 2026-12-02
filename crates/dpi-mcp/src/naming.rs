// Names of MCP tools and of their servers' namespaces, ported from `naming.ts`.
//
// Applications that name tools the same way rank and group them the same way in tool search and code
// mode, so the hash suffix has to be the original's: SHA-256 over `<server>\0<tool>`, first 8 hex
// digits of the digest. `sha2` gives the same bytes as `node:crypto`.

use sha2::{Digest, Sha256};

use crate::js_string::{first_line, trim};

/// Provider tool names are limited to 64 characters of `[A-Za-z0-9_-]`.
pub const MAX_TOOL_NAME_LENGTH: usize = 64;

/// `mcp__<server>__<tool>`, sanitized and shortened with a hash suffix when too long.
///
/// Like Codex, everything but `[A-Za-z0-9_]` becomes `_`, so the name is also the identifier code
/// mode scripts call it by. `is_taken` reports names used by a different MCP tool: sanitizing can map
/// two tools to one name (`a-b` and `a_b`), which then get the hash suffix.
pub fn create_mcp_tool_name(server: &str, tool: &str, is_taken: impl Fn(&str) -> bool) -> String {
    let name = sanitize_tool_name(&format!("mcp__{server}__{tool}"));
    if name.len() <= MAX_TOOL_NAME_LENGTH && !is_taken(&name) {
        return name;
    }
    let hash = tool_name_hash(server, tool);
    // `name.slice(0, 64 - 8 - 1)`: the separator and the hash replace the tail.
    let keep = MAX_TOOL_NAME_LENGTH - hash.len() - 1;
    let mut prefix: String = name.chars().take(keep).collect();
    // `slice` counts UTF-16 units; every character reaching here is `[A-Za-z0-9_]`, one unit each.
    prefix.truncate(keep);
    format!("{prefix}_{hash}")
}

/// `createMcpToolName` with no names taken, which is the common call.
pub fn mcp_tool_name(server: &str, tool: &str) -> String {
    create_mcp_tool_name(server, tool, |_| false)
}

/// `name.replace(/[^A-Za-z0-9_]/g, "_")`.
fn sanitize_tool_name(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// The first 8 hex digits of `sha256("<server>\0<tool>")`.
fn tool_name_hash(server: &str, tool: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(server.as_bytes());
    hasher.update([0u8]);
    hasher.update(tool.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(8);
    for byte in digest.iter().take(4) {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Namespace of a server's tools: `mcp__<server>` with `-` replaced by `_`, like the tool names.
///
/// Server names that differ only in `-` and `_` share a namespace, so a configuration must not have
/// both.
pub fn mcp_namespace(server: &str) -> String {
    format!("mcp__{}", server.replace('-', "_"))
}

/// A server's one-line summary for the system prompt: the first line of its configured
/// `description`, else of the instructions it sent in `initialize`; empty when it has neither.
pub fn mcp_server_summary(description: Option<&str>, instructions: Option<&str>) -> String {
    // `description?.trim() || instructions?.trim() || ""`: an all-whitespace description falls
    // through to the instructions.
    let description = description.map(trim).filter(|text| !text.is_empty());
    let instructions = instructions.map(trim).filter(|text| !text.is_empty());
    let text = description.or(instructions).unwrap_or("");
    trim(first_line(text)).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sanitized_to_identifier_characters() {
        assert_eq!(mcp_tool_name("docs", "search"), "mcp__docs__search");
        assert_eq!(
            mcp_tool_name("my-server", "get.item/v2"),
            "mcp__my_server__get_item_v2"
        );
    }

    #[test]
    fn long_names_keep_64_characters_and_a_stable_hash() {
        let long = mcp_tool_name("server", &"x".repeat(100));
        assert_eq!(long.chars().count(), 64);
        assert!(long.starts_with("mcp__server__xxx"));
        let suffix = &long[long.len() - 9..];
        assert!(suffix.starts_with('_'));
        assert!(suffix[1..].chars().all(|c| c.is_ascii_hexdigit()));
        // Stable, and different for a different tool that shares the prefix.
        assert_eq!(mcp_tool_name("server", &"x".repeat(100)), long);
        assert_ne!(
            mcp_tool_name("server", &format!("{}y", "x".repeat(100))),
            long
        );
        assert_ne!(
            mcp_tool_name("ser-ver", &"x".repeat(100)),
            mcp_tool_name("ser_ver", &"x".repeat(100))
        );
    }

    #[test]
    fn taken_names_get_the_hash_suffix() {
        let taken = mcp_tool_name("s", "a_b");
        assert_eq!(taken, "mcp__s__a_b");
        let second = create_mcp_tool_name("s", "a-b", |name| name == taken);
        assert!(second.starts_with("mcp__s__a_b_"));
        assert_ne!(
            create_mcp_tool_name("s", "a_b", |name| name == taken),
            second
        );
    }

    #[test]
    fn namespaces_replace_dashes() {
        assert_eq!(mcp_namespace("docs"), "mcp__docs");
        assert_eq!(mcp_namespace("my-server"), "mcp__my_server");
        assert_eq!(mcp_namespace("my-server"), mcp_namespace("my_server"));
    }

    #[test]
    fn summaries_take_the_first_non_empty_line() {
        assert_eq!(
            mcp_server_summary(Some(" Docs search.\nMore. "), Some("Ignored.")),
            "Docs search."
        );
        assert_eq!(
            mcp_server_summary(
                None,
                Some("\n  Web search for current information.\nDetails.")
            ),
            "Web search for current information."
        );
        assert_eq!(
            mcp_server_summary(Some("  "), Some("From instructions.")),
            "From instructions."
        );
        assert_eq!(mcp_server_summary(None, None), "");
    }
}
