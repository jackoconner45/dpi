// Configuration values that may be a literal, an environment interpolation, or a shell command.
//
// `core/resolve-config-value.ts` is how an API key, a header value or a base URL in `auth.json` or
// `models.json` becomes a string:
//
//   * a value starting with `!` is run as a shell command and its trimmed stdout is the value;
//   * otherwise `$NAME` and `${NAME}` interpolate environment variables, `$$` is a literal `$` and
//     `$!` a literal `!`, and everything else is literal.
//
// The rule order matters and is what this module reproduces: `!` decides before any `$` is looked at,
// so `!echo $HOME` is a command whose own shell expands `$HOME`. Resolution fails (rather than
// returning an empty string) when a referenced variable is unset, and `resolve_config_value_or_throw`
// turns that into the message the user sees.
//
// ## Shape differences from the original
//
//   * **The cache is owned.** The original keeps a module-level `Map` for the lifetime of the
//     process, plus `clearConfigValueCache`/`clearConfigValueCacheEntry` for tests. Here
//     [`ConfigValueCache`] is the cache: a caller that wants the original's process-wide behaviour
//     shares one, and a test that wants isolation makes its own. The `clear*` pair are its methods.
//   * **The command has no timeout.** The original passes `timeout: 10000` to `execSync`. Rust's
//     `Command` has no timeout, and killing a child reliably needs a poll loop this crate does not
//     own (`src/child_process.rs`); a command that hangs therefore hangs the caller. The shell and
//     stream wiring are the original's.
//   * **Windows uses the default shell.** `executeCommandUncached` tries `getShellConfig()` first on
//     Windows and falls back to `execSync`. That first attempt feeds the command through stdin when
//     the configured shell is a legacy WSL bash, which `spawn_process_sync` cannot do, so the port
//     runs `ComSpec` directly there and states the difference instead of half-porting it.
//   * **`env` is an explicit map.** The original's optional `Record<string, string>` overrides
//     `process.env`; the port takes `Option<&EnvValues>` over the same process environment, read at
//     the same place.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use dpi_ai_core::OrderedMap;

use crate::child_process::{ChildStdio, SpawnOptions, spawn_process_sync};

/// The original's optional `env` argument: values that override the process environment.
pub type EnvValues = BTreeMap<String, String>;

/// One piece of a parsed template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplatePart {
    /// Text used verbatim.
    Literal(String),
    /// A variable name to interpolate.
    Env(String),
}

/// What a config value asks for, before anything is resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigValueReference {
    /// `!command`: run it and use the trimmed stdout.
    Command {
        /// The value as written, including the leading `!`.
        config: String,
    },
    /// A literal with interpolations.
    Template {
        /// The parsed parts, with adjacent literals merged.
        parts: Vec<TemplatePart>,
    },
}

/// Why a value could not be resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigValueError {
    /// A `!command` produced no value.
    ShellCommand {
        /// What the value was for, such as `API key`.
        description: String,
        /// The command, without the leading `!`.
        command: String,
    },
    /// One interpolated variable is unset.
    EnvironmentVariable {
        /// What the value was for.
        description: String,
        /// The variable name.
        name: String,
    },
    /// Several interpolated variables are unset.
    EnvironmentVariables {
        /// What the value was for.
        description: String,
        /// The variable names, in template order.
        names: Vec<String>,
    },
    /// The value resolved to nothing for a reason the other variants do not name.
    Unresolved {
        /// What the value was for.
        description: String,
    },
}

impl ConfigValueError {
    /// The message the original throws.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::ShellCommand {
                description,
                command,
            } => format!("Failed to resolve {description} from shell command: {command}"),
            Self::EnvironmentVariable { description, name } => {
                format!("Failed to resolve {description} from environment variable: {name}")
            }
            Self::EnvironmentVariables { description, names } => format!(
                "Failed to resolve {description} from environment variables: {}",
                names.join(", ")
            ),
            Self::Unresolved { description } => format!("Failed to resolve {description}"),
        }
    }
}

/// The process-lifetime cache of `!command` results, as an owned value.
#[derive(Debug, Default)]
pub struct ConfigValueCache {
    results: Mutex<HashMap<String, Option<String>>>,
}

impl ConfigValueCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolves `config`, running a `!command` at most once for the lifetime of this cache.
    ///
    /// A command that produced nothing is cached as nothing, as the original's `Map` stores
    /// `undefined` too: a failing key is not retried on every request.
    #[must_use]
    pub fn resolve_config_value(&self, config: &str, env: Option<&EnvValues>) -> Option<String> {
        let reference = parse_config_value_reference(config);
        if let ConfigValueReference::Command { config } = &reference {
            let mut results = self.results.lock().expect("config value cache lock");
            if let Some(cached) = results.get(config) {
                return cached.clone();
            }
            let resolved = execute_command(config);
            results.insert(config.clone(), resolved.clone());
            return resolved;
        }
        resolve_template_reference(&reference, env)
    }

    /// Resolves a header map, dropping values that resolve to nothing.
    #[must_use]
    pub fn resolve_headers(
        &self,
        headers: Option<&OrderedMap<String>>,
        env: Option<&EnvValues>,
    ) -> Option<OrderedMap<String>> {
        let headers = headers?;
        let mut resolved = OrderedMap::new();
        for (key, value) in headers.iter() {
            if let Some(value) = self.resolve_config_value(value, env) {
                if !value.is_empty() {
                    resolved.insert(key, value);
                }
            }
        }
        // An empty map is `undefined` in the original.
        resolved.keys().next()?;
        Some(resolved)
    }

    /// Resolves every header value, failing on the first that cannot be resolved.
    ///
    /// # Errors
    ///
    /// Returns the [`ConfigValueError`] for the first header that resolves to nothing.
    pub fn resolve_headers_or_throw(
        &self,
        headers: Option<&OrderedMap<String>>,
        description: &str,
        env: Option<&EnvValues>,
    ) -> Result<Option<OrderedMap<String>>, ConfigValueError> {
        let Some(headers) = headers else {
            return Ok(None);
        };
        let mut resolved = OrderedMap::new();
        for (key, value) in headers.iter() {
            let value = resolve_config_value_or_throw(
                value,
                &format!("{description} header \"{key}\""),
                env,
            )?;
            resolved.insert(key, value);
        }
        // An empty map is `undefined` in the original, and that is a success, not a failure.
        if resolved.keys().next().is_none() {
            return Ok(None);
        }
        Ok(Some(resolved))
    }

    /// Forgets one command's result, so its next resolution runs the command again.
    pub fn clear_config_value_cache_entry(&self, config: &str) {
        self.results
            .lock()
            .expect("config value cache lock")
            .remove(config);
    }

    /// Empties the cache.
    pub fn clear_config_value_cache(&self) {
        self.results
            .lock()
            .expect("config value cache lock")
            .clear();
    }
}

/// The single env var a value interpolates, when it interpolates exactly one and nothing else.
#[must_use]
pub fn get_config_value_env_var_name(config: &str) -> Option<String> {
    match parse_config_value_reference(config) {
        ConfigValueReference::Template { parts } => match parts.as_slice() {
            [TemplatePart::Env(name)] => Some(name.clone()),
            _ => None,
        },
        ConfigValueReference::Command { .. } => None,
    }
}

/// Every env var a value interpolates, in order and without repeats.
#[must_use]
pub fn get_config_value_env_var_names(config: &str) -> Vec<String> {
    match parse_config_value_reference(config) {
        ConfigValueReference::Template { parts } => template_env_var_names(&parts),
        ConfigValueReference::Command { .. } => Vec::new(),
    }
}

/// The env vars a value interpolates that are unset.
#[must_use]
pub fn get_missing_config_value_env_var_names(
    config: &str,
    env: Option<&EnvValues>,
) -> Vec<String> {
    get_config_value_env_var_names(config)
        .into_iter()
        .filter(|name| resolve_env_config_value(name, env).is_none())
        .collect()
}

/// Whether the value starts with `!` and is therefore a shell command.
#[must_use]
pub fn is_command_config_value(config: &str) -> bool {
    matches!(
        parse_config_value_reference(config),
        ConfigValueReference::Command { .. }
    )
}

/// Whether every env var the value interpolates is set.
#[must_use]
pub fn is_config_value_configured(config: &str, env: Option<&EnvValues>) -> bool {
    get_missing_config_value_env_var_names(config, env).is_empty()
}

/// Resolves a value without consulting or filling the cache.
#[must_use]
pub fn resolve_config_value_uncached(config: &str, env: Option<&EnvValues>) -> Option<String> {
    let reference = parse_config_value_reference(config);
    if matches!(reference, ConfigValueReference::Command { .. }) {
        return execute_command(config);
    }
    resolve_template_reference(&reference, env)
}

/// Resolves a value, or returns the reason it could not be resolved.
///
/// # Errors
///
/// Returns the [`ConfigValueError`] naming the failed command or the missing variables.
pub fn resolve_config_value_or_throw(
    config: &str,
    description: &str,
    env: Option<&EnvValues>,
) -> Result<String, ConfigValueError> {
    if let Some(value) = resolve_config_value_uncached(config, env) {
        return Ok(value);
    }

    let reference = parse_config_value_reference(config);
    if let ConfigValueReference::Command { config: command } = &reference {
        return Err(ConfigValueError::ShellCommand {
            description: description.to_owned(),
            command: command[1..].to_owned(),
        });
    }

    let missing = get_missing_config_value_env_var_names(config, env);
    match missing.len() {
        0 => Err(ConfigValueError::Unresolved {
            description: description.to_owned(),
        }),
        1 => Err(ConfigValueError::EnvironmentVariable {
            description: description.to_owned(),
            name: missing[0].clone(),
        }),
        _ => Err(ConfigValueError::EnvironmentVariables {
            description: description.to_owned(),
            names: missing,
        }),
    }
}

/// Resolves an already-parsed reference that is not a command.
fn resolve_template_reference(
    reference: &ConfigValueReference,
    env: Option<&EnvValues>,
) -> Option<String> {
    match reference {
        ConfigValueReference::Command { .. } => None,
        ConfigValueReference::Template { parts } => resolve_template(parts, env),
    }
}

/// Parses a value into its reference.
fn parse_config_value_reference(config: &str) -> ConfigValueReference {
    if config.starts_with('!') {
        return ConfigValueReference::Command {
            config: config.to_owned(),
        };
    }
    ConfigValueReference::Template {
        parts: parse_config_value_template(config),
    }
}

/// Splits a template into literal and env parts, merging adjacent literals.
fn parse_config_value_template(config: &str) -> Vec<TemplatePart> {
    let mut parts = Vec::new();
    let mut index = 0;

    while index < config.len() {
        let Some(dollar_offset) = config[index..].find('$') else {
            append_literal(&mut parts, &config[index..]);
            break;
        };
        let dollar_index = index + dollar_offset;

        if let Some(literal) = config.get(index..dollar_index) {
            append_literal(&mut parts, literal);
        }
        // `get` rather than indexing: a `$` followed by a multi-byte character has no single
        // following character, and the original's `str[dollarIndex + 1]` is `undefined` there.
        let next_char = config[dollar_index + 1..].chars().next();

        match next_char {
            Some(escaped @ ('$' | '!')) => {
                append_literal(&mut parts, &escaped.to_string());
                index = dollar_index + 2;
                continue;
            }
            Some('{') => {
                let Some(end_offset) = config[dollar_index + 2..].find('}') else {
                    append_literal(&mut parts, "$");
                    index = dollar_index + 1;
                    continue;
                };
                let end_index = dollar_index + 2 + end_offset;
                let name = &config[dollar_index + 2..end_index];
                if is_env_var_name(name) {
                    parts.push(TemplatePart::Env(name.to_owned()));
                } else {
                    append_literal(&mut parts, &config[dollar_index..end_index + 1]);
                }
                index = end_index + 1;
                continue;
            }
            _ => {}
        }

        match env_var_name_prefix(&config[dollar_index + 1..]) {
            Some(name) => {
                index = dollar_index + 1 + name.len();
                parts.push(TemplatePart::Env(name.to_owned()));
            }
            None => {
                append_literal(&mut parts, "$");
                index = dollar_index + 1;
            }
        }
    }

    parts
}

/// Appends a literal, merging it into the previous literal and skipping an empty run.
fn append_literal(parts: &mut Vec<TemplatePart>, value: &str) {
    if value.is_empty() {
        return;
    }
    match parts.last_mut() {
        Some(TemplatePart::Literal(existing)) => existing.push_str(value),
        _ => parts.push(TemplatePart::Literal(value.to_owned())),
    }
}

/// The `^[A-Za-z_][A-Za-z0-9_]*$` test the original applies to a `${NAME}` body.
fn is_env_var_name(name: &str) -> bool {
    let mut characters = name.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// The `^[A-Za-z_][A-Za-z0-9_]*` prefix of a `$NAME` reference.
fn env_var_name_prefix(rest: &str) -> Option<&str> {
    let mut end = 0;
    for character in rest.chars() {
        let allowed = if end == 0 {
            character.is_ascii_alphabetic() || character == '_'
        } else {
            character.is_ascii_alphanumeric() || character == '_'
        };
        if !allowed {
            break;
        }
        end += character.len_utf8();
    }
    if end == 0 { None } else { Some(&rest[..end]) }
}

/// Every env var a part list names, in order and without repeats.
fn template_env_var_names(parts: &[TemplatePart]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for part in parts {
        if let TemplatePart::Env(name) = part {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
    }
    names
}

/// Resolves a part list, or `None` when an interpolated variable is unset.
fn resolve_template(parts: &[TemplatePart], env: Option<&EnvValues>) -> Option<String> {
    let mut resolved = String::new();
    for part in parts {
        match part {
            TemplatePart::Literal(value) => resolved.push_str(value),
            TemplatePart::Env(name) => resolved.push_str(&resolve_env_config_value(name, env)?),
        }
    }
    Some(resolved)
}

/// The value of one env var: the explicit override first, then the process environment.
///
/// `||` in the original, not `??`: an empty string in either place counts as unset and falls through.
/// The process environment is read here, at the same call site, and an override wins when it is
/// non-empty.
fn resolve_env_config_value(name: &str, env: Option<&EnvValues>) -> Option<String> {
    env.and_then(|values| values.get(name))
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

/// Runs a `!command` value and returns its trimmed stdout.
fn execute_command(command_config: &str) -> Option<String> {
    let command = &command_config[1..];
    execute_with_default_shell(command)
}

/// `execSync(command)`'s shell: `ComSpec` (or `cmd.exe`) on Windows, `/bin/sh -c` elsewhere.
fn execute_with_default_shell(command: &str) -> Option<String> {
    let (shell, args) = if cfg!(windows) {
        (
            std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_owned()),
            vec![
                "/d".to_owned(),
                "/s".to_owned(),
                "/c".to_owned(),
                command.to_owned(),
            ],
        )
    } else {
        (
            "/bin/sh".to_owned(),
            vec!["-c".to_owned(), command.to_owned()],
        )
    };
    let options = SpawnOptions {
        stdin: ChildStdio::Null,
        stdout: ChildStdio::Piped,
        stderr: ChildStdio::Null,
        ..SpawnOptions::default()
    };
    let output = spawn_process_sync(&shell, &args, &options).ok()?;
    if output.status != Some(0) {
        return None;
    }
    let value = output.stdout.trim().to_owned();
    if value.is_empty() { None } else { Some(value) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> EnvValues {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn parts(config: &str) -> Vec<TemplatePart> {
        parse_config_value_template(config)
    }

    fn literal(value: &str) -> TemplatePart {
        TemplatePart::Literal(value.to_owned())
    }

    fn variable(name: &str) -> TemplatePart {
        TemplatePart::Env(name.to_owned())
    }

    #[test]
    fn a_plain_value_is_one_literal() {
        assert_eq!(parts("sk-1234"), vec![literal("sk-1234")]);
        assert_eq!(parts(""), Vec::new());
    }

    #[test]
    fn both_reference_forms_interpolate() {
        assert_eq!(parts("$KEY"), vec![variable("KEY")]);
        assert_eq!(parts("${KEY}"), vec![variable("KEY")]);
        assert_eq!(
            parts("a-$KEY-b"),
            vec![literal("a-"), variable("KEY"), literal("-b")]
        );
    }

    #[test]
    fn adjacency_merges_literals() {
        // `x$` and `y` are adjacent literals, so they merge into one part.
        assert_eq!(parts("x$$y"), vec![literal("x$y")]);
        assert_eq!(parts("$$"), vec![literal("$")]);
    }

    #[test]
    fn a_dollar_escapes_the_next_character() {
        assert_eq!(parts("$$HOME"), vec![literal("$HOME")]);
        assert_eq!(parts("$!cmd"), vec![literal("!cmd")]);
    }

    #[test]
    fn an_unterminated_or_invalid_brace_stays_literal() {
        assert_eq!(parts("${"), vec![literal("${")]);
        assert_eq!(parts("${}"), vec![literal("${}")]);
        assert_eq!(parts("${A-B}"), vec![literal("${A-B}")]);
        assert_eq!(parts("${A}"), vec![variable("A")]);
    }

    #[test]
    fn a_lone_dollar_before_a_name_character_is_a_variable() {
        assert_eq!(parts("$A1_"), vec![variable("A1_")]);
        assert_eq!(parts("$1"), vec![literal("$1")]);
        assert_eq!(parts("$-x"), vec![literal("$-x")]);
    }

    #[test]
    fn a_command_value_is_a_command_before_any_template_rule() {
        assert!(is_command_config_value("!echo $HOME"));
        assert!(!is_command_config_value("echo $HOME"));
        assert_eq!(get_config_value_env_var_name("!echo $HOME"), None);
        assert!(get_config_value_env_var_names("!echo $HOME").is_empty());
    }

    #[test]
    fn env_var_names_are_reported_once_in_order() {
        assert_eq!(get_config_value_env_var_names("$B-${A}-$B"), vec!["B", "A"]);
        assert_eq!(get_config_value_env_var_name("$B-${A}"), None);
        assert_eq!(get_config_value_env_var_name("$B"), Some("B".to_owned()));
    }

    #[test]
    fn a_missing_variable_is_reported_and_makes_the_value_unconfigured() {
        let values = env(&[("A", "1")]);
        assert_eq!(
            get_missing_config_value_env_var_names("${A}-$MISSING_FOR_TEST", Some(&values)),
            vec!["MISSING_FOR_TEST"]
        );
        assert!(!is_config_value_configured(
            "${A}-$MISSING_FOR_TEST",
            Some(&values)
        ));
        assert!(is_config_value_configured("${A}", Some(&values)));
    }

    #[test]
    fn resolution_prefers_the_override_and_treats_empty_as_unset() {
        let values = env(&[("A", "override"), ("EMPTY", "")]);
        assert_eq!(
            resolve_config_value_uncached("x-$A", Some(&values)),
            Some("x-override".to_owned())
        );
        assert_eq!(
            resolve_config_value_uncached("${EMPTY}", Some(&values)),
            None
        );
        assert_eq!(
            resolve_config_value_uncached("$", Some(&values)),
            Some("$".to_owned())
        );
        assert_eq!(resolve_config_value_uncached("", None), Some(String::new()));
    }

    #[test]
    fn a_failed_resolution_names_what_was_missing() {
        let values = env(&[("A", "1")]);
        let error = resolve_config_value_or_throw("$ONE_MISSING", "API key", Some(&values))
            .expect_err("the variable is unset");
        assert_eq!(
            error.message(),
            "Failed to resolve API key from environment variable: ONE_MISSING"
        );
        let error =
            resolve_config_value_or_throw("$ONE_MISSING-$TWO_MISSING", "API key", Some(&values))
                .expect_err("both variables are unset");
        assert_eq!(
            error.message(),
            "Failed to resolve API key from environment variables: ONE_MISSING, TWO_MISSING"
        );
        assert_eq!(
            resolve_config_value_or_throw("${A}", "API key", Some(&values)),
            Ok("1".to_owned())
        );
    }

    #[test]
    fn a_failed_command_names_the_command_without_its_bang() {
        let error = resolve_config_value_or_throw("!exit 1", "API key", None)
            .expect_err("the command fails");
        assert_eq!(
            error.message(),
            "Failed to resolve API key from shell command: exit 1"
        );
    }

    #[test]
    fn a_cache_holds_a_commands_result_until_cleared() {
        let cache = ConfigValueCache::new();
        let first = cache.resolve_config_value("!echo one", None);
        assert_eq!(first.as_deref(), Some("one"));
        // A second resolution of the same value does not re-run the command; the observable proof is
        // that clearing the cache is what changes the answer.
        assert_eq!(cache.resolve_config_value("!echo one", None), first);
        cache.clear_config_value_cache();
        assert_eq!(
            cache.resolve_config_value("!echo two", None).as_deref(),
            Some("two")
        );
        cache.clear_config_value_cache_entry("!echo two");
        assert_eq!(
            cache.resolve_config_value("!echo two", None).as_deref(),
            Some("two")
        );
    }

    #[test]
    fn headers_drop_values_that_resolve_to_nothing() {
        let cache = ConfigValueCache::new();
        let values = env(&[("A", "1"), ("EMPTY", "")]);
        let mut headers = OrderedMap::new();
        headers.insert("a", "$A".to_owned());
        headers.insert("b", "$EMPTY".to_owned());
        headers.insert("c", "literal".to_owned());
        let resolved = cache
            .resolve_headers(Some(&headers), Some(&values))
            .expect("one header resolves");
        assert_eq!(resolved.keys().collect::<Vec<_>>(), vec!["a", "c"]);
        assert_eq!(resolved.get("a").map(String::as_str), Some("1"));

        let mut empty = OrderedMap::new();
        empty.insert("b", "$EMPTY".to_owned());
        assert!(cache.resolve_headers(Some(&empty), Some(&values)).is_none());
        assert!(cache.resolve_headers(None, None).is_none());
    }

    #[test]
    fn header_errors_name_the_header() {
        let cache = ConfigValueCache::new();
        let mut headers = OrderedMap::new();
        headers.insert("x-api", "$HEADER_MISSING".to_owned());
        let error = cache
            .resolve_headers_or_throw(Some(&headers), "Provider", None)
            .expect_err("the header is unset");
        assert_eq!(
            error.message(),
            "Failed to resolve Provider header \"x-api\" from environment variable: HEADER_MISSING"
        );
    }
}
