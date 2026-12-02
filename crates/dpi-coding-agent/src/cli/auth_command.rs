// Auth subcommand parsing, argument validation, and credential extraction, ported from
// `cli/auth-command.ts`.

use std::fmt;

use dpi_ai::auth::AuthResult;

use crate::cli::args::Args;
use crate::config::DEFAULT_APP_NAME;

/// Subcommand kind under `dpi auth ...`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthCommandKind {
    Check,
    ApiKey,
    BearerToken,
}

impl AuthCommandKind {
    /// CLI subcommand display name.
    #[must_use]
    pub fn command_name(self) -> &'static str {
        match self {
            Self::Check => "auth check",
            Self::ApiKey => "auth print-api-key",
            Self::BearerToken => "auth print-bearer-token",
        }
    }

    /// CLI usage line for `self`.
    #[must_use]
    pub fn usage(self) -> String {
        match self {
            Self::Check => {
                format!(
                    "{DEFAULT_APP_NAME} auth check --provider <provider> [--json] [--credentials] [--no-refresh]"
                )
            }
            Self::ApiKey => {
                format!(
                    "{DEFAULT_APP_NAME} auth print-api-key --provider <provider> [--model <model>]"
                )
            }
            Self::BearerToken => {
                format!(
                    "{DEFAULT_APP_NAME} auth print-bearer-token --provider <provider> [--model <model>] [--min-expiry <duration>]"
                )
            }
        }
    }
}

/// Parsed `dpi auth {check,print-api-key,print-bearer-token}` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthCommand {
    pub kind: AuthCommandKind,
    pub args: Vec<String>,
    pub json: bool,
    pub credentials: bool,
    pub no_refresh: bool,
    pub min_expiry_ms: Option<u64>,
}

/// Validation or parse failure for `dpi auth` CLI invocations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthCommandError {
    pub message: String,
}

impl AuthCommandError {
    /// Creates an auth command error with `message`.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for AuthCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AuthCommandError {}

/// Returns the subcommand name for `kind`.
#[must_use]
pub fn get_auth_command_name(kind: AuthCommandKind) -> &'static str {
    kind.command_name()
}

/// Returns the CLI usage string for `kind`.
#[must_use]
pub fn get_auth_command_usage(kind: AuthCommandKind) -> String {
    kind.usage()
}

/// Whether `args` requests `dpi auth` help.
#[must_use]
pub fn is_auth_command_help(args: &[String]) -> bool {
    args.first().is_some_and(|a| a == "auth")
        && (args.get(1).is_none()
            || args.get(1).is_some_and(|a| a == "help")
            || args.iter().any(|a| a == "--help" || a == "-h"))
}

/// Full help text printed by `dpi auth` / `dpi auth help`.
#[must_use]
pub fn format_auth_command_help() -> String {
    format!(
        "\
Usage:
  {DEFAULT_APP_NAME} auth login <provider> [--api-key] [--no-browser]
  {DEFAULT_APP_NAME} auth logout <provider>
  {DEFAULT_APP_NAME} auth print-api-key [--provider <provider>] [--model <model>]
  {DEFAULT_APP_NAME} auth print-bearer-token [--provider <provider>] [--model <model>] [--min-expiry <duration>]
  {DEFAULT_APP_NAME} auth check [--provider <provider>] [--model <model>] [--json] [--credentials] [--no-refresh]

Log in to and out of model providers, print their credentials for external clients, or check that they are ready.
Credentials are stored in ~/.dpi/agent/auth.json.

Commands:
  login <provider>        Sign in with an account in the browser, or save an API key, then exit
  logout <provider>       Remove the stored credentials; environment variables and models.json stay
  print-api-key           Print the resolved API key
  print-bearer-token      Print a resolved OAuth bearer token (refreshes if expired)
  check                   Print ready, not_ready, or invalid; exit with 0, 1, or 2

Options for print-api-key, print-bearer-token, and check (at least one is required):
  --provider <provider>   Resolve credentials for a provider
  --model <model>         Resolve credentials from a model

Options for login:
  --api-key               Save an API key instead of signing in with an account
  --no-browser            Do not open a browser; use another sign-in method, e.g. device code

Other options:
  --min-expiry <duration> Minimum remaining token lifetime for print-bearer-token, e.g. 30m or 1h
  --json                  Print the check result as JSON
  --credentials           Emit the credential from check, or include it in JSON output
  --no-refresh            Do not refresh expired OAuth credentials during check"
    )
}

/// Prints `dpi auth` help text to stdout.
pub fn print_auth_command_help() {
    println!("{}", format_auth_command_help());
}

fn parse_duration_ms(value: &str) -> Option<u64> {
    let lower = value.to_ascii_lowercase();
    let (digits, mult) = if let Some(d) = lower.strip_suffix("ms") {
        (d, 1u64)
    } else if let Some(d) = lower.strip_suffix('s') {
        (d, 1_000u64)
    } else if let Some(d) = lower.strip_suffix('m') {
        (d, 60_000u64)
    } else {
        (lower.strip_suffix('h')?, 3_600_000u64)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(mult)
}

/// Parses `auth check`, `auth print-api-key`, and `auth print-bearer-token` invocations.
///
/// Returns `Ok(None)` when `args` does not begin with `"auth"`.
///
/// # Errors
/// Returns [`AuthCommandError`] on unknown subcommands or invalid flag combinations.
pub fn parse_auth_command(args: &[String]) -> Result<Option<AuthCommand>, AuthCommandError> {
    if args.first().map(String::as_str) != Some("auth") {
        return Ok(None);
    }

    let kind = match args.get(1).map(String::as_str) {
        Some("check") => AuthCommandKind::Check,
        Some("print-api-key") => AuthCommandKind::ApiKey,
        Some("print-bearer-token") => AuthCommandKind::BearerToken,
        other => {
            let sub = other.unwrap_or("");
            return Err(AuthCommandError::new(format!(
                "Unknown auth command \"{sub}\". Use \"{DEFAULT_APP_NAME} auth login\", \"{DEFAULT_APP_NAME} auth logout\", \"{DEFAULT_APP_NAME} auth print-api-key\", \"{DEFAULT_APP_NAME} auth print-bearer-token\", or \"{DEFAULT_APP_NAME} auth check\"."
            )));
        }
    };

    let mut command_args = Vec::new();
    let mut json = false;
    let mut credentials = false;
    let mut no_refresh = false;
    let mut min_expiry_ms = None;

    let mut index = 2usize;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--min-expiry" {
            if kind != AuthCommandKind::BearerToken {
                return Err(AuthCommandError::new(
                    "--min-expiry is only supported by print-bearer-token",
                ));
            }
            index += 1;
            let value = args.get(index).map(String::as_str).unwrap_or("");
            let Some(parsed_ms) = parse_duration_ms(value) else {
                return Err(AuthCommandError::new(
                    "--min-expiry must use a duration such as 30m or 1h",
                ));
            };
            min_expiry_ms = Some(parsed_ms);
            index += 1;
            continue;
        }
        if arg == "--json" || arg == "--credentials" || arg == "--no-refresh" {
            if kind != AuthCommandKind::Check {
                return Err(AuthCommandError::new(format!(
                    "{arg} is only supported by auth check"
                )));
            }
            match arg.as_str() {
                "--json" => json = true,
                "--credentials" => credentials = true,
                _ => no_refresh = true,
            }
            index += 1;
            continue;
        }
        command_args.push(arg.clone());
        index += 1;
    }

    Ok(Some(AuthCommand {
        kind,
        args: command_args,
        json,
        credentials,
        no_refresh,
        min_expiry_ms,
    }))
}

/// Validates parsed arguments for `auth check`, `print-api-key`, and `print-bearer-token`.
///
/// # Errors
/// Returns [`AuthCommandError`] if unknown flags, extra positional args, or missing provider/model appear.
pub fn validate_auth_command_args(
    args: &Args,
    kind: AuthCommandKind,
) -> Result<(Option<String>, Option<String>), AuthCommandError> {
    let provider = args
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let model = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some((option, _)) = args.unknown_flags.first() {
        return Err(AuthCommandError::new(format!(
            "Unknown option --{option} for \"{}\".",
            kind.command_name()
        )));
    }
    if args.api_key.is_some() || !args.messages.is_empty() || !args.file_args.is_empty() {
        return Err(AuthCommandError::new(
            "Auth commands only accept --provider and --model",
        ));
    }
    if provider.is_none() && model.is_none() {
        let message = match kind {
            AuthCommandKind::Check => {
                "Auth checks require --provider <provider> or --model <model>"
            }
            AuthCommandKind::ApiKey | AuthCommandKind::BearerToken => {
                "Credential printing requires --provider <provider> or --model <model>"
            }
        };
        return Err(AuthCommandError::new(message));
    }
    Ok((provider, model))
}

/// Extracts a credential string from `auth` (`api_key`, else `Authorization: Bearer <token>`).
#[must_use]
pub fn get_auth_credential(auth: Option<&AuthResult>) -> Option<String> {
    let auth = auth?;
    if let Some(api_key) = auth.auth.api_key.as_deref()
        && !api_key.is_empty()
    {
        return Some(api_key.to_owned());
    }
    let headers = auth.auth.headers.as_ref()?;
    for (name, value) in headers.iter() {
        if name.eq_ignore_ascii_case("authorization")
            && let Some(value) = value
        {
            let trimmed = value.trim();
            if trimmed.len() > 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
                let token = trimmed[7..].trim();
                if !token.is_empty() {
                    return Some(token.to_owned());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_auth_check_and_duration_flags() {
        let parsed = parse_auth_command(&[
            "auth".into(),
            "print-bearer-token".into(),
            "--min-expiry".into(),
            "30m".into(),
            "--provider".into(),
            "radius".into(),
        ])
        .expect("parse")
        .expect("command");
        assert_eq!(parsed.kind, AuthCommandKind::BearerToken);
        assert_eq!(parsed.min_expiry_ms, Some(30 * 60_000));
        assert_eq!(parsed.args, vec!["--provider", "radius"]);
    }

    #[test]
    fn rejects_invalid_flags_across_subcommands() {
        let err = parse_auth_command(&[
            "auth".into(),
            "check".into(),
            "--min-expiry".into(),
            "5m".into(),
        ])
        .expect_err("must fail");
        assert!(err.message.contains("--min-expiry"));

        let err2 = parse_auth_command(&["auth".into(), "print-api-key".into(), "--json".into()])
            .expect_err("must fail");
        assert!(err2.message.contains("--json"));
    }

    #[test]
    fn extracts_bearer_token_case_insensitively() {
        let mut headers = dpi_ai_core::ProviderHeaders::default();
        headers.insert("Authorization", Some("bearer secret-token-123".to_owned()));
        let mut auth = AuthResult::default();
        auth.auth.headers = Some(headers);
        assert_eq!(
            get_auth_credential(Some(&auth)).as_deref(),
            Some("secret-token-123")
        );
    }
}
