// `dpi config`: the resource-scope selector, and the trust decision it needs first.
//
// Ported from `handleConfigCommand` in `package-manager-cli.ts`. The command has three parts and only
// the middle one is UI: parse the flags, decide whether the project's resources may be read and
// written, then resolve both scopes' resources and hand them to the selector. This module keeps them
// separate so the parse and the trust rule are testable without a terminal.
//
// ## The flags, and why the order is the order
//
// `-l` selects the project scope, `-a`/`-na` decide trust for this run only. A local run on an
// untrusted project is refused before the selector opens, because the selector's project tab would
// otherwise be writable against a project the user has not approved.
//
// ## Deviations
//
//   * **No extension `project_trust` handlers.** `resolveProjectTrusted` asks the loaded extensions
//     first; this crate's `DefaultResourceLoader` exposes the project-trust load as a result set, not
//     as the runner that resolver takes, so the store and `defaultProjectTrust` decide.
//   * **No built-in extension names.** The package manager takes them so a package can replace a
//     built-in; this crate's built-in extensions are not enumerable by name yet, so resolution runs
//     with none. A package that declares `builtin:<name>` still resolves the resource itself.

use crate::cli::config_selector::{ConfigSelectorOptions, select_config};
use crate::core::package_manager::{DefaultPackageManager, PackageManagerOptions, ResolvedPaths};
use crate::core::resource_loader::format_package_install_warning;
use crate::core::source_info::{SourceOrigin, SourceScope};
use crate::modes::interactive::components::config_selector::{
    ConfigWriteScope, MetadataOrigin, MetadataScope, PathMetadata as SelectorPathMetadata,
    ResolvedPaths as SelectorPaths, ResolvedResource as SelectorResource, ScopedResolvedPaths,
};
use crate::package_manager_cli::{
    config_command_help, config_command_usage, report_settings_errors,
};

/// The flags `dpi config` accepts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigArgs {
    /// `-l`/`--local`: edit the project scope.
    pub local: bool,
    /// `-a`/`--approve` or `-na`/`--no-approve`: the trust override for this run.
    pub trust_override: Option<bool>,
    /// `-h`/`--help`.
    pub help: bool,
}

/// What a parse decided: flags, the error line to print, or "not this command".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigParse {
    /// Run the command with these flags.
    Run(ConfigArgs),
    /// Print this text and exit 1.
    Error(String),
    /// Not a `config` invocation.
    NotConfig,
}

/// `handleConfigCommand`'s argument scan.
///
/// A `-`-prefixed token this command does not know is an error that names the command's usage; a bare
/// token is an unexpected argument. That split is the original's, and it matters: `pi config foo` and
/// `dpi config --foo` are different mistakes with different advice.
pub fn parse_config_args(args: &[String]) -> ConfigParse {
    let Some((command, rest)) = args.split_first() else {
        return ConfigParse::NotConfig;
    };
    if command != "config" {
        return ConfigParse::NotConfig;
    }
    if rest.iter().any(|arg| arg == "-h" || arg == "--help") {
        return ConfigParse::Run(ConfigArgs {
            help: true,
            ..ConfigArgs::default()
        });
    }
    let mut parsed = ConfigArgs::default();
    for arg in rest {
        match arg.as_str() {
            "-l" | "--local" => parsed.local = true,
            "-a" | "--approve" => parsed.trust_override = Some(true),
            "-na" | "--no-approve" => parsed.trust_override = Some(false),
            other if other.starts_with('-') => {
                return ConfigParse::Error(format!(
                    "Unknown option {other} for \"config\".\nUse \"{} --help\" or \"{}\".",
                    crate::config::DEFAULT_APP_NAME,
                    config_command_usage()
                ));
            }
            other => {
                return ConfigParse::Error(format!(
                    "Unexpected argument {other}.\nUsage: {}",
                    config_command_usage()
                ));
            }
        }
    }
    ConfigParse::Run(parsed)
}

/// `handleConfigCommand`: `None` when this is not a `config` invocation, else the exit code.
///
/// The selector blocks until the user closes it, so this call owns the terminal for its duration.
pub async fn run(args: &[String]) -> Option<i32> {
    let flags = match parse_config_args(args) {
        ConfigParse::NotConfig => return None,
        ConfigParse::Error(message) => {
            for line in message.lines() {
                eprintln!("{line}");
            }
            return Some(1);
        }
        ConfigParse::Run(flags) => flags,
    };
    if flags.help {
        print!("{}", config_command_help());
        // `printConfigCommandHelp` prints one `console.log` of a template that already ends in a
        // newline, so the command writes the blank line after the options. `print!` alone drops it.
        println!();
        return Some(0);
    }

    let Ok(cwd) = std::env::current_dir() else {
        eprintln!(
            "Error: The current working directory no longer exists. Change to an existing directory and try again."
        );
        return Some(1);
    };
    let cwd = cwd.to_string_lossy().into_owned();
    let agent_dir = crate::config::get_agent_dir(&crate::config::PackageInfo::defaults());
    let trusted = match project_trusted(&cwd, &agent_dir, flags.trust_override) {
        Ok(trusted) => trusted,
        Err(message) => {
            eprintln!("Warning: {message}");
            false
        }
    };
    let mut settings = crate::cli::session_builder::startup_settings_manager(&cwd, &agent_dir);
    settings.set_project_trusted(trusted);
    if flags.local && !trusted {
        eprintln!("Project is not trusted. Use --approve to modify local resource config.");
        return Some(1);
    }
    for line in report_settings_errors(&mut settings, "config command") {
        eprintln!("{line}");
    }

    let global_settings = crate::cli::session_builder::startup_settings_manager(&cwd, &agent_dir);
    let global = DefaultPackageManager::new(PackageManagerOptions::new(&cwd, &agent_dir))
        .resolve(&global_settings)
        .await;
    let project = if trusted {
        DefaultPackageManager::new(PackageManagerOptions::new(&cwd, &agent_dir))
            .resolve(&settings)
            .await
    } else {
        // An untrusted project's resources are not resolved at all, so the selector shows the global
        // set in both tabs - which is what the project tab actually contributes.
        global.clone()
    };
    let mut warnings: Vec<String> = global
        .install_failures
        .iter()
        .chain(project.install_failures.iter())
        .map(format_package_install_warning)
        .collect();
    warnings.sort();
    warnings.dedup();
    for warning in warnings {
        eprintln!("Warning: {warning}");
    }

    let scoped = ScopedResolvedPaths {
        global: selector_paths(&global),
        project: selector_paths(&project),
    };
    select_config(ConfigSelectorOptions {
        resolved_paths: &scoped,
        settings_manager: settings,
        cwd: &cwd,
        agent_dir: &agent_dir,
        write_scope: if flags.local {
            ConfigWriteScope::Project
        } else {
            ConfigWriteScope::Global
        },
        project_mode_available: trusted,
    });
    Some(0)
}

/// `resolveProjectTrusted` for this command: override, "nothing to protect", store, default policy.
///
/// The command runs before any session exists and its selector is not the trust prompt, so it shares
/// the runtime's no-UI rule rather than re-deriving it.
fn project_trusted(
    cwd: &str,
    agent_dir: &str,
    override_value: Option<bool>,
) -> Result<bool, String> {
    let default_project_trust =
        crate::cli::session_builder::startup_settings_manager(cwd, agent_dir)
            .string_at("defaultProjectTrust")
            .unwrap_or_else(|| {
                crate::settings_defaults::SETTINGS_DEFAULTS
                    .default_project_trust
                    .to_owned()
            });
    crate::cli::session_builder::resolve_project_trusted_without_ui(
        cwd,
        agent_dir,
        override_value,
        &default_project_trust,
    )
}

/// The package manager's resolved paths as the selector takes them.
///
/// The two records live in two modules (the composer's and the component's) and are the same shape, so
/// this is a field-by-field mapping rather than a conversion trait: a field added to either side is a
/// compile error here instead of a silently dropped value.
fn selector_paths(paths: &ResolvedPaths) -> SelectorPaths {
    let scope = |scope: SourceScope| match scope {
        SourceScope::User => MetadataScope::User,
        SourceScope::Project => MetadataScope::Project,
        SourceScope::Temporary => MetadataScope::Temporary,
    };
    let resource = |resource: &crate::core::package_manager::ResolvedResource| SelectorResource {
        path: resource.path.clone(),
        enabled: resource.enabled,
        metadata: SelectorPathMetadata {
            origin: match resource.metadata.origin {
                SourceOrigin::Package => MetadataOrigin::Package,
                SourceOrigin::TopLevel => MetadataOrigin::TopLevel,
            },
            scope: scope(resource.metadata.scope),
            source: resource.metadata.source.clone(),
            base_dir: resource.metadata.base_dir.clone(),
        },
    };
    SelectorPaths {
        extensions: paths.extensions.iter().map(resource).collect(),
        skills: paths.skills.iter().map(resource).collect(),
        prompts: paths.prompts.iter().map(resource).collect(),
        themes: paths.themes.iter().map(resource).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn only_the_config_command_is_recognised() {
        assert_eq!(parse_config_args(&args(&["list"])), ConfigParse::NotConfig);
        assert_eq!(parse_config_args(&[]), ConfigParse::NotConfig);
        assert_eq!(
            parse_config_args(&args(&["config"])),
            ConfigParse::Run(ConfigArgs::default())
        );
    }

    #[test]
    fn the_flags_are_the_originals() {
        let parsed = parse_config_args(&args(&["config", "-l", "-na"]));
        assert_eq!(
            parsed,
            ConfigParse::Run(ConfigArgs {
                local: true,
                trust_override: Some(false),
                help: false,
            })
        );
        assert_eq!(
            parse_config_args(&args(&["config", "--help"])),
            ConfigParse::Run(ConfigArgs {
                local: false,
                trust_override: None,
                help: true,
            })
        );
    }

    #[test]
    fn an_unknown_option_and_an_extra_argument_are_different_mistakes() {
        let ConfigParse::Error(option) = parse_config_args(&args(&["config", "--foo"])) else {
            panic!("an unknown option is an error");
        };
        assert!(option.starts_with("Unknown option --foo"), "{option}");
        assert!(option.contains("config [-l]"), "{option}");

        let ConfigParse::Error(argument) = parse_config_args(&args(&["config", "foo"])) else {
            panic!("an extra argument is an error");
        };
        assert!(
            argument.starts_with("Unexpected argument foo."),
            "{argument}"
        );
        assert!(argument.contains("Usage: dpi config"), "{argument}");
    }

    #[test]
    fn a_help_flag_wins_over_an_unknown_one() {
        // `-h` is checked before the scan, which is the original's order: `pi config --foo -h` shows
        // the help rather than complaining about `--foo`.
        assert_eq!(
            parse_config_args(&args(&["config", "--foo", "-h"])),
            ConfigParse::Run(ConfigArgs {
                help: true,
                ..ConfigArgs::default()
            })
        );
    }
}
