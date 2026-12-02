// The `dpi mcp` subcommand's process-side wrapper.
//
// `extensions/mcp/cli.ts` holds the command; this module is the name the entry point calls, because
// every subcommand's dispatcher lives under `cli/`.

use crate::extensions::mcp::cli::{McpCommandOptions, run_mcp_command};

/// Runs the `mcp` subcommand family and answers the process exit code.
///
/// `cwd` and `agent_dir` are the session's project directory and agent directory, which the command
/// reads its two `mcp.json` files, `mcp-auth.json` and `trust.json` from.
pub async fn run(args: &[String], cwd: &str, agent_dir: &str) -> i32 {
    let options = McpCommandOptions::new(cwd, agent_dir);
    run_mcp_command(args, &options).await
}
