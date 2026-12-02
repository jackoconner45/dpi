// The PowerShell tool: the shell tool with PowerShell's exit-code rule and UTF-8 output prefix.
//
// `core/tools/powershell.ts`. It is the shell tool with three differences, and each exists for a
// Windows PowerShell 5.1 behaviour rather than a PowerShell one:
//
//   * **A UTF-8 output prefix.** `[Console]::OutputEncoding` defaults to the ANSI code page, so native
//     command output arrives mangled; the prefix sets it and swallows the failure on a host that
//     refuses.
//   * **An exit-code suffix, for 5.1 only.** 5.1 turns a redirected native stderr into an error record
//     and sets `$?` to false, so `git push 2>&1 | Select-Object -Last 3` exits 1 although git exited 0.
//     The suffix re-checks `$LASTEXITCODE` and the error id and exits 0 when the only failure was that
//     record. The lone `;` before it keeps an unfinished last statement a parse error instead of letting
//     it continue into the suffix and run.
//   * **No suffix after a trailing backtick**, because the backtick would continue the user's last line
//     into the suffix.
//
// Everything else - the schema, the output accumulator, the truncation notices, the renderer - is the
// shell tool's, which is why this module builds one from [`crate::core::tools::bash`]'s factory rather
// than repeating it.

use std::sync::Arc;

use dpi_agent::AgentTool;
use dpi_ai_core::{ConstrainedSampling, ConstrainedSamplingConfig, Extra, SchemaStrictness};

use crate::core::tools::bash::{
    BashOperations, BashSpawnHook, BashToolDetails, BashToolOptions, ExecError, ExecOptions,
    LocalShellOperations, ShellToolConfig, create_shell_tool_definition,
};
use crate::core::tools::tool_definition_wrapper::ExecutableTool;
use crate::shell::{ShellConfig, ShellError, get_power_shell_config};

/// `UTF8_OUTPUT_PREFIX`: sets the console encoding, ignoring a host that refuses.
pub const UTF8_OUTPUT_PREFIX: &str =
    "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n";

/// `WINDOWS_POWERSHELL_EXIT_SUFFIX`, applied only to `powershell.exe` (5.1) and never after a backtick.
pub const WINDOWS_POWERSHELL_EXIT_SUFFIX: &str = "\n;\nif ($?) { exit 0 }\nif (($LASTEXITCODE -eq 0) -and (\"$($Error[0].FullyQualifiedErrorId)\" -like \"NativeCommandError*\")) { exit 0 }\nexit 1";

/// `powershellToolSystemPromptContribution.snippet`.
pub const POWERSHELL_TOOL_SNIPPET: &str = "Execute PowerShell commands";

/// `powershellToolSystemPromptContribution.guidelines`.
pub const POWERSHELL_TOOL_GUIDELINES: &[&str] =
    &["You can inspect DPI_* environment variables for current model and session details."];

/// The aliases the original re-exports, which are the shell tool's types.
pub use crate::core::tools::bash::{
    BashSpawnContext as PowerShellSpawnContext, BashSpawnHook as PowerShellSpawnHook,
    BashToolDetails as PowerShellToolDetails,
};

/// `PowerShellToolOptions`: the three shell options PowerShell exposes.
pub type PowerShellToolOptions = BashToolOptions;

/// `PowerShellOperations`: the shell tool's operations.
pub type PowerShellOperations = Arc<dyn BashOperations>;

/// The command PowerShell runs for one call, `createLocalPowerShellOperations`'s string.
///
/// Split out because it is pure: the prefix, the command and the suffix, with the suffix chosen by the
/// resolved shell's basename and the command's last character.
#[must_use]
pub fn wrap_powershell_command(command: &str, shell_path: &str) -> String {
    // `win32.basename`, not this host's `Path::file_name`: the configured shell is a Windows path even
    // when the port is running on a machine that does not thread `\` as a separator, which is exactly
    // the case a test on Linux is in.
    let basename = shell_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(shell_path)
        .to_lowercase();
    let is_windows_powershell = basename == "powershell.exe";
    let suffix = if is_windows_powershell && !command.ends_with('`') {
        WINDOWS_POWERSHELL_EXIT_SUFFIX
    } else {
        ""
    };
    format!("{UTF8_OUTPUT_PREFIX}{command}{suffix}")
}

/// `createLocalPowerShellOperations`: PowerShell over dpi's local shell.
#[must_use]
pub fn create_local_power_shell_operations() -> Arc<dyn BashOperations> {
    Arc::new(PowerShellOperationsImpl {
        inner: LocalShellOperations::new(
            "PowerShell",
            Arc::new(get_power_shell_config as fn() -> Result<ShellConfig, ShellError>),
        ),
    })
}

/// The local PowerShell backend, `createLocalShellOperations("PowerShell", getPowerShellConfig)`.
struct PowerShellOperationsImpl {
    /// The shell runner this wraps. The original wraps the same function the bash tool uses and only
    /// changes the command string it hands it.
    inner: LocalShellOperations,
}

impl std::fmt::Debug for PowerShellOperationsImpl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PowerShellOperations")
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl BashOperations for PowerShellOperationsImpl {
    async fn exec(
        &self,
        command: &str,
        cwd: &str,
        options: ExecOptions<'_>,
    ) -> Result<i32, ExecError> {
        // The shell configuration is read here, not by the wrapper, so the suffix can depend on it.
        let shell_config = match get_power_shell_config() {
            Ok(config) => config,
            Err(error) => {
                return Err(ExecError::Failed {
                    message: error.to_string(),
                });
            }
        };
        let wrapped = wrap_powershell_command(command, &shell_config.shell);
        self.inner.exec(&wrapped, cwd, options).await
    }
}

/// `powershellToolConfig`: the shell configuration PowerShell runs with.
#[must_use]
pub fn powershell_tool_config() -> ShellToolConfig {
    ShellToolConfig {
        name: "powershell".to_owned(),
        label: "powershell".to_owned(),
        shell_name: "PowerShell".to_owned(),
        prompt: "PS>".to_owned(),
        prompt_snippet: POWERSHELL_TOOL_SNIPPET.to_owned(),
        prompt_guidelines: Some(
            POWERSHELL_TOOL_GUIDELINES
                .iter()
                .map(|line| (*line).to_owned())
                .collect(),
        ),
        temp_file_prefix: "dpi-powershell".to_owned(),
    }
}

/// `createPowerShellToolDefinition`: the shell tool with PowerShell's configuration.
///
/// The operations default to [`create_local_power_shell_operations`], which is the original's
/// `options?.operations ?? createLocalPowerShellOperations()`.
#[must_use]
pub fn create_power_shell_tool_definition(
    cwd: &str,
    options: PowerShellToolOptions,
) -> ExecutableTool {
    let operations = options
        .operations
        .clone()
        .unwrap_or_else(create_local_power_shell_operations);
    create_shell_tool_definition(
        cwd,
        &powershell_tool_config(),
        BashToolOptions {
            operations: Some(operations),
            ..options
        },
    )
}

/// `createPowerShellTool`: the tool the runtime executes.
#[must_use]
pub fn create_power_shell_tool(cwd: &str, options: PowerShellToolOptions) -> Arc<dyn AgentTool> {
    create_power_shell_tool_definition(cwd, options).into_agent_tool()
}

/// The constrained-sampling request every shell tool makes, so a caller building one by hand need not
/// repeat the literal.
#[must_use]
pub fn powershell_constrained_sampling() -> ConstrainedSampling {
    ConstrainedSampling::Config(ConstrainedSamplingConfig::JsonSchema {
        strict: SchemaStrictness::Prefer,
        extra: Extra::new(),
    })
}

/// A spawn hook is unused by PowerShell itself; named so the type reads as the original's alias does.
pub type PowerShellSpawnHookAlias = BashSpawnHook;

/// The details type, named as PowerShell names it in the original's re-export.
pub type PowerShellDetails = BashToolDetails;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_utf8_prefix_is_emitted_first_and_swallows_a_failure() {
        let wrapped = wrap_powershell_command("Get-ChildItem", "pwsh.exe");
        assert!(wrapped.starts_with(UTF8_OUTPUT_PREFIX));
        assert!(wrapped.contains("Get-ChildItem"));
        assert!(
            !wrapped.contains(WINDOWS_POWERSHELL_EXIT_SUFFIX),
            "PowerShell 7 gets no suffix"
        );
    }

    #[test]
    fn only_windows_powershell_5_1_gets_the_exit_suffix() {
        let wrapped = wrap_powershell_command(
            "git push",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        );
        assert!(wrapped.ends_with(WINDOWS_POWERSHELL_EXIT_SUFFIX));
        // The suffix starts with a lone `;` so an unfinished statement is a parse error.
        assert!(WINDOWS_POWERSHELL_EXIT_SUFFIX.starts_with("\n;\nif ($?)"));
        assert_eq!(
            wrap_powershell_command("git push", "/usr/bin/pwsh"),
            format!("{UTF8_OUTPUT_PREFIX}git push")
        );
    }

    #[test]
    fn a_trailing_backtick_suppresses_the_suffix() {
        let wrapped = wrap_powershell_command("Write-Host x `", "powershell.exe");
        assert!(!wrapped.contains(WINDOWS_POWERSHELL_EXIT_SUFFIX));
        assert!(wrapped.ends_with('`'), "the user's line stays last");
    }

    #[test]
    fn the_suffix_rechecks_the_last_exit_code_and_the_error_id() {
        assert!(WINDOWS_POWERSHELL_EXIT_SUFFIX.contains("$LASTEXITCODE -eq 0"));
        assert!(WINDOWS_POWERSHELL_EXIT_SUFFIX.contains("NativeCommandError*"));
        assert!(WINDOWS_POWERSHELL_EXIT_SUFFIX.ends_with("exit 1"));
    }

    #[test]
    fn the_tool_config_carries_the_powershell_names() {
        let config = powershell_tool_config();
        assert_eq!(config.name, "powershell");
        assert_eq!(config.label, "powershell");
        assert_eq!(config.shell_name, "PowerShell");
        assert_eq!(config.prompt, "PS>");
        assert_eq!(config.temp_file_prefix, "dpi-powershell");
    }

    #[test]
    fn the_system_prompt_contribution_is_the_originals() {
        assert_eq!(POWERSHELL_TOOL_SNIPPET, "Execute PowerShell commands");
        assert_eq!(POWERSHELL_TOOL_GUIDELINES.len(), 1);
        assert!(POWERSHELL_TOOL_GUIDELINES[0].contains("DPI_*"));
    }

    #[test]
    fn the_definition_is_a_powershell_shell_tool() {
        let definition =
            create_power_shell_tool_definition("/work", PowerShellToolOptions::default());
        assert_eq!(definition.definition.name, "powershell");
        assert_eq!(definition.definition.label, "powershell");
        assert!(definition.definition.description.contains("PowerShell"));
    }
}
