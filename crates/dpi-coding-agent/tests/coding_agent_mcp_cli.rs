// `dpi mcp`: the command surface against a real `mcp.json`, with no network.
//
// Every case drives [`dpi_coding_agent::extensions::mcp::cli::run_mcp_command`] with a scratch agent
// directory and project, captures the exact log and error lines, and compares them with the
// original's text (`packages/coding-agent/src/extensions/mcp/cli.ts`). Servers are either disabled or
// never connected (`login`/`logout` validate their arguments before a connection is opened), so no
// case reaches a network or a child process.
//
// The scratch directory is the task's fixed location under `/home/malachi/.hermes/cache/scratch`,
// not `std::env::temp_dir()`: the paths appear in the asserted lines and must be stable across runs.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use dpi_coding_agent::extensions::mcp::cli::{McpCommandOptions, run_mcp_command};
use serde_json::json;

const SCRATCH_ROOT: &str = "/home/malachi/.hermes/cache/scratch";

/// The help page, with the app name and config directory the original interpolates.
const HELP: &str = r#"Usage:
  dpi mcp add <server> [options] -- <command> [args...]
  dpi mcp add <server> [options] --url <url>
  dpi mcp remove <server> [-l]
  dpi mcp list [--json]
  dpi mcp login <server> [-l] [--timeout <seconds>]
  dpi mcp logout <server> [-l]

Configure and check MCP servers and sign in to OAuth servers without starting a session.
Reads ~/.dpi/agent/mcp.json and, in trusted projects, .dpi/mcp.json.

Commands:
  add <server>            Add or replace a server in mcp.json
  remove <server>         Remove a server from mcp.json
  list                    Show state, tools, and errors (exits 1 on failure)
  login <server>          Sign in through the browser
  logout <server>         Delete the stored OAuth credentials

Options for add, remove, login, and logout:
  -l, --local             Use .dpi/mcp.json in the current project instead of the global file

Options for add:
  --url <url>             Streamable HTTP server URL (instead of a command)
  --env <KEY=VALUE>       Environment variable for a stdio server (repeatable)
  --cwd <dir>             Working directory for a stdio server
  --header <KEY=VALUE>    HTTP header (repeatable)
  --bearer-token-env-var <NAME>
                          Send "Authorization: Bearer ${NAME}"
  --oauth-client-id <id>  Pre-registered OAuth client id
  --oauth-client-secret <secret>
                          OAuth client secret (may be ${NAME} or !command)
  --oauth-callback-port <port>
                          Fixed OAuth callback port
  --oauth-client-name <name>
                          Client name sent when registering with the OAuth server
  --oauth-client-registration <mode>
                          auto (default), cimd, or dcr
  --exposure <mode>       codemode (default), deferred, direct, or hidden
  --description <text>    What the server offers, shown in the system prompt

Other options:
  --json                  Print the list as JSON
  --timeout <seconds>     Time limit for the whole sign-in (default: 300)"#;

/// One test's directories and captured output.
struct Harness {
    agent_dir: PathBuf,
    cwd: PathBuf,
    log: Arc<Mutex<Vec<String>>>,
    error: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    fn new(name: &str) -> Self {
        let root =
            Path::new(SCRATCH_ROOT).join(format!("dpi-mcp-cli-rs-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let agent_dir = root.join("agent");
        let cwd = root.join("project");
        std::fs::create_dir_all(&agent_dir).expect("agent directory");
        std::fs::create_dir_all(&cwd).expect("project directory");
        Self {
            agent_dir: std::fs::canonicalize(agent_dir).expect("absolute agent directory"),
            cwd: std::fs::canonicalize(cwd).expect("absolute project directory"),
            log: Arc::new(Mutex::new(Vec::new())),
            error: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn options(&self) -> McpCommandOptions {
        let log = Arc::clone(&self.log);
        let error = Arc::clone(&self.error);
        McpCommandOptions {
            log: Some(Arc::new(move |line: &str| {
                log.lock().expect("log").push(line.to_string());
            })),
            error: Some(Arc::new(move |line: &str| {
                error.lock().expect("error").push(line.to_string());
            })),
            // A supplied opener turns the interactive prompt off, as `options.openUrl` does.
            open_url: Some(Arc::new(|_url: &str| {})),
            ..McpCommandOptions::new(&self.cwd, &self.agent_dir)
        }
    }

    fn global_config(&self) -> PathBuf {
        self.agent_dir.join("mcp.json")
    }

    fn project_config(&self) -> PathBuf {
        self.cwd.join(".dpi").join("mcp.json")
    }

    fn write(&self, path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("config directory");
        }
        std::fs::write(path, text).expect("written config");
    }

    async fn run(&self, args: &[&str]) -> (i32, Vec<String>, Vec<String>) {
        self.log.lock().expect("log").clear();
        self.error.lock().expect("error").clear();
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let code = run_mcp_command(&args, &self.options()).await;
        let log = self.log.lock().expect("log").clone();
        let error = self.error.lock().expect("error").clone();
        (code, log, error)
    }
}

#[tokio::test]
async fn the_help_page_is_the_original_text() {
    let harness = Harness::new("help");
    let (code, log, error) = harness.run(&[]).await;
    assert_eq!(code, 0);
    assert_eq!(log, vec![HELP.to_string()]);
    assert!(error.is_empty());

    for args in [
        vec!["help"],
        vec!["--help"],
        vec!["list", "-h"],
        vec!["add", "--help"],
    ] {
        let (code, log, _) = harness.run(&args).await;
        assert_eq!(code, 0, "{args:?}");
        assert_eq!(log, vec![HELP.to_string()], "{args:?}");
    }
}

#[tokio::test]
async fn an_empty_config_lists_the_two_files() {
    let harness = Harness::new("empty");
    let (code, log, error) = harness.run(&["list"]).await;
    assert_eq!(code, 0);
    assert_eq!(
        log,
        vec![format!(
            "No MCP servers configured. Add them to {} or .dpi/mcp.json.",
            harness.global_config().display()
        )]
    );
    assert!(error.is_empty());
}

#[tokio::test]
async fn a_disabled_server_is_reported_without_connecting() {
    let harness = Harness::new("disabled");
    harness.write(
        &harness.global_config(),
        r#"{
  "mcpServers": {
    "docs": {
      "command": "/usr/bin/echo",
      "args": ["hi"],
      "enabled": false
    }
  }
}
"#,
    );
    let (code, log, error) = harness.run(&["list"]).await;
    assert_eq!(code, 0);
    assert_eq!(
        log,
        vec![
            "docs: disabled (codemode, global)".to_string(),
            "  /usr/bin/echo hi".to_string(),
        ]
    );
    assert!(error.is_empty());
}

#[tokio::test]
async fn list_json_prints_the_original_object() {
    let harness = Harness::new("json");
    harness.write(
        &harness.global_config(),
        r#"{
  "mcpServers": {
    "docs": {
      "command": "/usr/bin/echo",
      "args": ["hi"],
      "enabled": false
    }
  }
}
"#,
    );
    let source = harness.global_config().display().to_string();
    let expected = r#"{
  "servers": [
    {
      "name": "docs",
      "scope": "global",
      "source": "__SOURCE__",
      "enabled": false,
      "exposure": "codemode",
      "transport": "/usr/bin/echo hi",
      "state": "disabled",
      "tools": []
    }
  ],
  "errors": []
}"#
    .replace("__SOURCE__", &source);
    let (code, log, error) = harness.run(&["list", "--json"]).await;
    assert_eq!(code, 0);
    assert_eq!(log, vec![expected]);
    assert!(error.is_empty());
}

#[tokio::test]
async fn a_config_that_is_not_a_server_map_is_reported_and_fails_the_list() {
    let harness = Harness::new("config-error");
    harness.write(&harness.global_config(), "[]\n");
    let (code, log, error) = harness.run(&["list"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        log,
        vec![format!(
            "config error: {}: expected an object with an \"mcpServers\" object",
            harness.global_config().display()
        )]
    );
    assert!(error.is_empty());
}

#[tokio::test]
async fn list_rejects_a_positional_argument() {
    let harness = Harness::new("list-usage");
    let (code, log, error) = harness.run(&["list", "extra"]).await;
    assert_eq!(code, 1);
    assert!(log.is_empty());
    assert_eq!(
        error,
        vec!["Usage: dpi mcp list [--json]\nUse \"dpi mcp --help\" for usage.".to_string()]
    );
}

#[tokio::test]
async fn add_writes_the_server_and_prints_the_next_step() {
    let harness = Harness::new("add");
    let path = harness.global_config();
    let (code, log, error) = harness
        .run(&["add", "docs", "--", "/usr/bin/echo", "hi"])
        .await;
    assert_eq!(code, 0, "{error:?}");
    assert_eq!(
        log,
        vec![
            format!("Added global MCP server \"docs\" in {}.", path.display()),
            "Check it with: dpi mcp list".to_string(),
        ]
    );
    assert!(error.is_empty());
    assert_eq!(
        std::fs::read_to_string(&path).expect("the config was written"),
        r#"{
  "mcpServers": {
    "docs": {
      "command": "/usr/bin/echo",
      "args": [
        "hi"
      ]
    }
  }
}
"#
    );

    // Adding the same name again replaces it, and the file keeps one entry.
    let (code, log, _) = harness
        .run(&["add", "docs", "--", "/usr/bin/echo", "bye"])
        .await;
    assert_eq!(code, 0);
    assert_eq!(
        log,
        vec![
            format!("Replaced global MCP server \"docs\" in {}.", path.display()),
            "Check it with: dpi mcp list".to_string(),
        ]
    );
    let text = std::fs::read_to_string(&path).expect("rewritten config");
    assert_eq!(text.matches("\"docs\"").count(), 1);
    assert!(text.contains("\"bye\""));
}

#[tokio::test]
async fn add_url_reports_that_oauth_may_be_needed() {
    let harness = Harness::new("add-url");
    let path = harness.global_config();
    let (code, log, error) = harness
        .run(&[
            "add",
            "api",
            "--url",
            "https://example.test/mcp",
            "--header",
            "X-A=1",
        ])
        .await;
    assert_eq!(code, 0, "{error:?}");
    assert_eq!(
        log,
        vec![
            format!("Added global MCP server \"api\" in {}.", path.display()),
            "Check it with: dpi mcp list. If it requires sign-in: dpi mcp login api".to_string(),
        ]
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("the config was written"),
        r#"{
  "mcpServers": {
    "api": {
      "url": "https://example.test/mcp",
      "headers": {
        "X-A": "1"
      }
    }
  }
}
"#
    );
}

#[tokio::test]
async fn add_bearer_and_oauth_options_are_written_in_the_original_order() {
    let harness = Harness::new("add-oauth");
    let path = harness.global_config();
    let (code, log, _) = harness
        .run(&[
            "add",
            "api",
            "--url",
            "https://example.test/mcp",
            "--bearer-token-env-var",
            "TOKEN",
            "--oauth-client-id",
            "cid",
            "--oauth-callback-port",
            "7788",
        ])
        .await;
    assert_eq!(code, 0);
    // The bearer header counts as Authorization, so no sign-in hint.
    assert_eq!(
        log,
        vec![
            format!("Added global MCP server \"api\" in {}.", path.display()),
            "Check it with: dpi mcp list".to_string(),
        ]
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("the config was written"),
        r#"{
  "mcpServers": {
    "api": {
      "url": "https://example.test/mcp",
      "headers": {
        "Authorization": "Bearer ${TOKEN}"
      },
      "oauth": {
        "clientId": "cid",
        "callbackPort": 7788
      }
    }
  }
}
"#
    );
}

#[tokio::test]
async fn add_local_warns_that_an_untrusted_project_ignores_the_file() {
    let harness = Harness::new("add-local");
    let path = harness.project_config();
    let (code, log, error) = harness
        .run(&["add", "local", "-l", "--", "/bin/true"])
        .await;
    assert_eq!(code, 0, "{error:?}");
    assert_eq!(
        log,
        vec![
            format!("Added project MCP server \"local\" in {}.", path.display()),
            format!(
                "The project is not trusted, so {} is ignored until you start dpi in the project and trust it.",
                path.display()
            ),
            "Check it with: dpi mcp list".to_string(),
        ]
    );
}

#[tokio::test]
async fn add_argument_errors_are_the_original_text() {
    let harness = Harness::new("add-errors");

    let (code, _, error) = harness.run(&["add", "s", "--bogus"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec!["Unknown option --bogus.\nUse \"dpi mcp --help\" for usage.".to_string()]
    );

    let (code, _, error) = harness.run(&["add", "s", "--url"]).await;
    assert_eq!(code, 1);
    assert_eq!(error, vec!["--url needs a value.".to_string()]);

    let (code, _, error) = harness.run(&["add", "s"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec![
            "Usage: dpi mcp add <server> [options] (--url <url> | -- <command> [args...])\nUse \"dpi mcp --help\" for usage."
                .to_string()
        ]
    );

    let (code, _, error) = harness
        .run(&[
            "add",
            "s",
            "--url",
            "https://example.test",
            "--",
            "/bin/true",
        ])
        .await;
    assert_eq!(code, 1);
    assert_eq!(
        error[0],
        "Usage: dpi mcp add <server> [options] (--url <url> | -- <command> [args...])\nUse \"dpi mcp --help\" for usage."
    );

    let (code, _, error) = harness
        .run(&["add", "s", "--header", "X=1", "--", "/bin/true"])
        .await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec!["--header only applies to HTTP servers (--url).".to_string()]
    );

    let (code, _, error) = harness
        .run(&["add", "s", "--url", "https://example.test", "--env", "A=1"])
        .await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec!["--env only applies to stdio servers.".to_string()]
    );

    let (code, _, error) = harness
        .run(&["add", "s", "--env", "NOVALUE", "--", "/bin/true"])
        .await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec!["--env expects KEY=VALUE, got \"NOVALUE\".".to_string()]
    );

    let (code, _, error) = harness
        .run(&["add", "s", "--exposure", "nope", "--", "/bin/true"])
        .await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec![
            "server \"s\": exposure must be one of \"codemode\", \"deferred\", \"direct\", \"hidden\""
                .to_string()
        ]
    );
}

#[tokio::test]
async fn remove_removes_and_explains_where_the_server_lives() {
    let harness = Harness::new("remove");
    let global = harness.global_config();
    let project = harness.project_config();
    harness
        .run(&["add", "docs", "--", "/usr/bin/echo", "hi"])
        .await;

    let (code, log, error) = harness.run(&["remove", "docs"]).await;
    assert_eq!(code, 0, "{error:?}");
    assert_eq!(
        log,
        vec![format!(
            "Removed global MCP server \"docs\" from {}.",
            global.display()
        )]
    );

    let (code, _, error) = harness.run(&["remove", "docs"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec![format!(
            "No global MCP server named \"docs\" in {}.",
            global.display()
        )]
    );

    // A global server is named when `--local` looks in the project.
    harness
        .run(&["add", "docs", "--", "/usr/bin/echo", "hi"])
        .await;
    let (code, _, error) = harness.run(&["remove", "docs", "-l"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec![format!(
            "No project MCP server named \"docs\" in {}. It is defined in {}; omit --local.",
            project.display(),
            global.display()
        )]
    );

    // And a project server, in the other direction.
    harness.run(&["remove", "docs"]).await;
    harness
        .run(&["add", "docs", "-l", "--", "/usr/bin/echo", "hi"])
        .await;
    let (code, _, error) = harness.run(&["remove", "docs"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec![format!(
            "No global MCP server named \"docs\" in {}. It is defined in {}; use --local.",
            global.display(),
            project.display()
        )]
    );
}

#[tokio::test]
async fn an_untrusted_project_file_is_ignored_with_a_note() {
    let harness = Harness::new("untrusted");
    harness.write(
        &harness.project_config(),
        r#"{"mcpServers": {"docs": {"command": "/bin/true", "enabled": false}}}"#,
    );
    let (code, log, _) = harness.run(&["list"]).await;
    assert_eq!(code, 0);
    let note = format!(
        "{} is ignored because the project is not trusted. Start dpi in the project to trust it.",
        harness.project_config().display()
    );
    assert_eq!(
        log,
        vec![
            format!(
                "No MCP servers configured. Add them to {} or .dpi/mcp.json.",
                harness.global_config().display()
            ),
            note,
        ]
    );
}

#[tokio::test]
async fn a_trusted_project_file_is_read() {
    let harness = Harness::new("trusted");
    harness.write(
        &harness.project_config(),
        r#"{"mcpServers": {"docs": {"command": "/bin/true", "enabled": false}}}"#,
    );
    let cwd = harness.cwd.display().to_string();
    harness.write(
        &harness.agent_dir.join("trust.json"),
        &serde_json::to_string(&json!({ cwd: true })).expect("trust JSON"),
    );
    let (code, log, _) = harness.run(&["list"]).await;
    assert_eq!(code, 0);
    assert_eq!(
        log,
        vec![
            "docs: disabled (codemode, project)".to_string(),
            "  /bin/true".to_string(),
        ]
    );
}

#[tokio::test]
async fn login_and_logout_validate_arguments_before_connecting() {
    let harness = Harness::new("login");
    harness.write(
        &harness.global_config(),
        r#"{"mcpServers": {
  "stdio": {"command": "/bin/true"},
  "api": {"url": "https://example.test/mcp"},
  "vk": {"url": "https://example.test/mcp", "auth": {"provider": "openai"}},
  "guarded": {"url": "https://example.test/mcp", "headers": {"Authorization": "Bearer x"}}
}}"#,
    );

    let (code, _, error) = harness.run(&["login"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec!["Usage: dpi mcp login <server> [-l]\nUse \"dpi mcp --help\" for usage.".to_string()]
    );

    let (code, _, error) = harness.run(&["login", "missing"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec!["No MCP server named \"missing\". Configured: stdio, api, vk, guarded.".to_string()]
    );

    let (code, _, error) = harness.run(&["login", "ap"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec![
            "No MCP server named \"ap\". Did you mean \"api\"? Configured: stdio, api, vk, guarded."
                .to_string()
        ]
    );

    let (code, _, error) = harness.run(&["login", "stdio"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec![
            "MCP server \"stdio\" does not use OAuth. Only HTTP servers without an Authorization header do."
                .to_string()
        ]
    );

    let (code, _, error) = harness.run(&["login", "guarded"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec![
            "MCP server \"guarded\" does not use OAuth. Only HTTP servers without an Authorization header do."
                .to_string()
        ]
    );

    let (code, _, error) = harness.run(&["login", "vk"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec![
            "MCP server \"vk\" uses the credentials of provider \"openai\". Run \"dpi auth login openai\"."
                .to_string()
        ]
    );

    let (code, _, error) = harness.run(&["login", "api", "--timeout", "abc"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec!["--timeout must be a positive number of seconds.".to_string()]
    );

    let (code, _, error) = harness.run(&["login", "api", "--timeout", "0"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec!["--timeout must be a positive number of seconds.".to_string()]
    );

    let (code, _, error) = harness.run(&["login", "api", "-l"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec![format!(
            "MCP server \"api\" is defined in {}, not in the project; omit --local.",
            harness.global_config().display()
        )]
    );

    let (code, _, error) = harness.run(&["logout", "vk"]).await;
    assert_eq!(code, 1);
    assert_eq!(
        error,
        vec![
            "MCP server \"vk\" uses the credentials of provider \"openai\". Run \"dpi auth logout openai\"."
                .to_string()
        ]
    );
}

#[tokio::test]
async fn logout_removes_stored_credentials() {
    let harness = Harness::new("logout");
    let url = "https://example.test/mcp";
    harness.write(
        &harness.global_config(),
        &format!(r#"{{"mcpServers": {{"api": {{"url": "{url}"}}}}}}"#),
    );

    let (code, log, error) = harness.run(&["logout", "api"]).await;
    assert_eq!(code, 0, "{error:?}");
    assert_eq!(
        log,
        vec!["No stored credentials for MCP server \"api\".".to_string()]
    );

    // A stored state under the server's key is what `logout` deletes.
    let key = format!("{}|{url}", dpi_mcp::mcp_namespace("api"));
    harness.write(
        &harness.agent_dir.join("mcp-auth.json"),
        &serde_json::to_string(&json!({ key: { "serverUrl": url } })).expect("auth JSON"),
    );
    let (code, log, error) = harness.run(&["logout", "api"]).await;
    assert_eq!(code, 0, "{error:?}");
    assert_eq!(log, vec!["Signed out of MCP server \"api\".".to_string()]);
    let stored = std::fs::read_to_string(harness.agent_dir.join("mcp-auth.json")).expect("store");
    assert!(!stored.contains("example.test"));
}

#[tokio::test]
async fn unknown_commands_report_the_command_and_the_hint() {
    let harness = Harness::new("unknown");
    for command in ["test", "logs", "nonsense"] {
        let (code, log, error) = harness.run(&[command]).await;
        assert_eq!(code, 1, "{command}");
        assert!(log.is_empty(), "{command}");
        assert_eq!(
            error,
            vec![format!(
                "Unknown mcp command \"{command}\".\nUse \"dpi mcp --help\" for usage."
            )],
            "{command}"
        );
    }
}
