// Pointing the built-in Radius MCP server at a Radius login.
//
// `core/radius-mcp.ts`. After `/login radius`, the Radius MCP server has to send that provider's token
// rather than run its own OAuth sign-in, which is what `auth: { provider: "radius" }` on the server's
// entry does. This module decides the entry: reuse a global server that already points at the gateway,
// or add one under a name whose tool namespace is free.
//
// ## The gateway URL
//
// The original imports `RADIUS_MCP_URL` from `core/radius.ts`. That module is ported
// ([`crate::radius`]), so this one re-exports the constant rather than defining a second copy of it,
// and the two cannot drift: the comparison below is against the same URL `radius.ts` builds.
//
// ## Why `projectTrusted` is false
//
// The plan is a change to the *global* `mcp.json` only: a project file must not decide where a
// credential goes, so the project config is not read at all, trusted or not.

use std::path::{Path, PathBuf};

use dpi_ai_core::JsonObject;
use dpi_mcp::mcp_namespace;

use crate::extensions::mcp::config::{McpConfigLoadOptions, load_mcp_config};
use crate::mcp_servers::McpServerConfig;

/// The gateway the built-in Radius provider signs in to, re-exported from [`crate::radius`].
pub use crate::radius::DEFAULT_RADIUS_GATEWAY;

/// The MCP endpoint of that gateway, re-exported from [`crate::radius`].
pub use crate::radius::RADIUS_MCP_URL;

/// A change to the global `mcp.json` that points the Radius MCP server at a Radius login.
#[derive(Clone, Debug, PartialEq)]
pub struct RadiusMcpServerPlan {
    /// The `mcp.json` to write the entry to.
    pub mcp_path: PathBuf,
    /// The server's name, which is `radius` unless that name is taken.
    pub name: String,
    /// The entry, which is an HTTP server sending the provider's token.
    pub config: McpServerConfig,
}

/// The global `mcp.json` entry that makes the Radius MCP server use the login of `provider_id`.
///
/// Returns `None` when a global server already sends that login to the gateway: there is nothing to
/// change, and rewriting the file would only churn it.
#[must_use]
pub fn plan_radius_mcp_server(
    provider_id: &str,
    agent_dir: &Path,
    cwd: &Path,
) -> Option<RadiusMcpServerPlan> {
    let loaded = load_mcp_config(&McpConfigLoadOptions {
        agent_dir: agent_dir.to_path_buf(),
        cwd: cwd.to_path_buf(),
        project_trusted: false,
    });
    let existing = loaded.servers.iter().find(|server| {
        server
            .config
            .url()
            .is_some_and(|url| normalize_url(url) == normalize_url(RADIUS_MCP_URL))
    });
    if let Some(existing) = existing {
        if existing.config.auth_provider() == Some(provider_id) {
            return None;
        }
    }
    let name = match existing {
        Some(existing) => existing.name.clone(),
        None => free_name(
            &loaded
                .servers
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
        ),
    };
    let mut entry = match existing {
        Some(existing) => existing.config.as_object().clone(),
        None => {
            let mut entry = JsonObject::new();
            entry.insert("url", RADIUS_MCP_URL);
            entry
        }
    };
    let mut auth = JsonObject::new();
    auth.insert("provider", provider_id);
    entry.insert("auth", auth);
    // `auth` replaces the MCP OAuth sign-in rather than sitting beside it: both would answer the same
    // 401, and the entry would be ambiguous.
    entry.remove("oauth");
    Some(RadiusMcpServerPlan {
        mcp_path: agent_dir.join("mcp.json"),
        name,
        config: McpServerConfig::Http(entry),
    })
}

/// A URL without its trailing slashes, which is how the original compares gateway URLs.
#[must_use]
pub fn normalize_url(url: &str) -> &str {
    url.trim_end_matches('/')
}

/// `radius`, or the first `radius-mcp`-style name whose namespace no configured server uses.
///
/// The suffix starts at one and counts up: `radius` is preferred, then `radius-mcp`, then
/// `radius-mcp-2`, and so on. Namespaces replace `-` with `_`, so a server already called
/// `radius_mcp` reserves `radius-mcp` as well.
#[must_use]
pub fn free_name(existing: &[&str]) -> String {
    let namespaces: Vec<String> = existing.iter().map(|name| mcp_namespace(name)).collect();
    let mut name = "radius".to_string();
    let mut suffix = 1;
    while namespaces.contains(&mcp_namespace(&name)) {
        name = if suffix == 1 {
            "radius-mcp".to_string()
        } else {
            format!("radius-mcp-{suffix}")
        };
        suffix += 1;
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dpi-radius-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch directory");
        dir
    }

    #[test]
    fn a_missing_server_is_added_as_radius() {
        let dir = scratch("add");
        let plan = plan_radius_mcp_server("radius", &dir, &dir).expect("a plan");
        assert_eq!(plan.name, "radius");
        assert_eq!(plan.mcp_path, dir.join("mcp.json"));
        assert_eq!(plan.config.url(), Some(RADIUS_MCP_URL));
        assert_eq!(plan.config.auth_provider(), Some("radius"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_existing_gateway_server_is_reused_and_its_oauth_removed() {
        let dir = scratch("reuse");
        std::fs::write(
            dir.join("mcp.json"),
            r#"{"mcpServers":{"docs":{"url":"https://radius.pi.dev/mcp/","oauth":{"scope":"read"}}}}"#,
        )
        .expect("written");
        let plan = plan_radius_mcp_server("radius", &dir, &dir).expect("a plan");
        assert_eq!(plan.name, "docs");
        assert_eq!(plan.config.auth_provider(), Some("radius"));
        assert!(
            plan.config.as_object().get("oauth").is_none(),
            "the OAuth settings were removed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_server_that_already_uses_the_login_needs_no_change() {
        let dir = scratch("none");
        std::fs::write(
            dir.join("mcp.json"),
            r#"{"mcpServers":{"radius":{"url":"https://radius.pi.dev/mcp","auth":{"provider":"radius"}}}}"#,
        )
        .expect("written");
        assert!(plan_radius_mcp_server("radius", &dir, &dir).is_none());
        // A different provider still needs the change.
        assert!(plan_radius_mcp_server("other", &dir, &dir).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_taken_name_gets_a_free_one() {
        assert_eq!(free_name(&[]), "radius");
        assert_eq!(free_name(&["docs"]), "radius");
        assert_eq!(free_name(&["radius"]), "radius-mcp");
        assert_eq!(free_name(&["radius", "radius-mcp"]), "radius-mcp-2");
        // A namespace collision counts: `radius_mcp` reserves `radius-mcp`'s namespace.
        assert_eq!(free_name(&["radius", "radius_mcp"]), "radius-mcp-2");
    }

    #[test]
    fn a_project_file_is_never_consulted() {
        let dir = scratch("project");
        let project = dir.join("project");
        std::fs::create_dir_all(project.join(crate::trust_manager::CONFIG_DIR_NAME))
            .expect("config dir");
        std::fs::write(
            project
                .join(crate::trust_manager::CONFIG_DIR_NAME)
                .join("mcp.json"),
            r#"{"mcpServers":{"radius":{"url":"https://radius.pi.dev/mcp","auth":{"provider":"radius"}}}}"#,
        )
        .expect("written");
        // Trusted or not, the plan looks only at the agent directory.
        assert!(plan_radius_mcp_server("radius", &dir, &project).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn urls_compare_without_trailing_slashes() {
        assert_eq!(
            normalize_url("https://a.example/mcp/"),
            "https://a.example/mcp"
        );
        assert_eq!(
            normalize_url("https://a.example/mcp"),
            "https://a.example/mcp"
        );
    }
}
