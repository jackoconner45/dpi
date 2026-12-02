# Environment Variables

dpi uses environment variables in three ways:

- Variables such as `DPI_OFFLINE` configure the dpi process.
- dpi sets process markers so child processes can identify dpi as the launching agent.
- Commands run by the LLM-callable shell tools receive `DPI_*` variables describing the current session.

Provider API-key variables are documented separately in [Providers](providers.md#use-an-api-key-from-the-environment).

## Process Marker

The CLI and RPC entry points set two process markers:

- `AI_AGENT=dpi` is a generic marker that lets tooling identify dpi as the agent that launched the process.
- `DPI_CODING_AGENT=true` is dpi-specific and lets child processes detect that they run inside dpi.

Child processes inherit both markers. They are not session-specific and are not set automatically when dpi is embedded through the SDK.

## Shell Tool Session Environment

Commands run by the `bash` and `powershell` tools receive the current dpi session state:

| Variable | Description |
|----------|-------------|
| `DPI_SESSION_ID` | Current session ID |
| `DPI_SESSION_FILE` | Absolute path to the current session JSONL file; unset for ephemeral sessions |
| `DPI_PROVIDER` | Currently selected model provider |
| `DPI_MODEL` | Currently selected model ID |
| `DPI_REASONING_LEVEL` | Current effective reasoning level: `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max` |

The values are resolved when each command starts. Switching models or changing the reasoning level therefore affects the next shell command without restarting dpi. `DPI_PROVIDER` and `DPI_MODEL` identify the selected dpi model, not a different upstream model that a router may choose internally.

When asked which model or provider is running, inspect these variables instead of inferring the answer from the system prompt:

```bash
printf '%s/%s\n' "$DPI_PROVIDER" "$DPI_MODEL"
printf 'reasoning=%s session=%s\n' "$DPI_REASONING_LEVEL" "$DPI_SESSION_ID"
```

The session file can be inspected directly when the session is persistent:

```bash
if [ -n "$DPI_SESSION_FILE" ]; then
  tail -n 1 "$DPI_SESSION_FILE"
fi
```

These variables are injected into the LLM-callable `bash` and `powershell` tools. They are not injected into user-entered `!` or `!!` commands.

### Custom Shell Tools

Tools created with `createBashTool()` or `createPowerShellTool()` expose the session environment by default when registered with dpi. Injection happens before `spawnHook`, so a hook receives the variables in `ctx.env`:

```typescript
const bashTool = createBashTool(cwd, {
  spawnHook: (ctx) => ({
    ...ctx,
    env: { ...ctx.env, CI: "1" },
  }),
});
```

Disable session metadata independently of the spawn hook:

```typescript
const powershellTool = createPowerShellTool(cwd, {
  exposeSessionEnvironment: false,
  spawnHook: (ctx) => ctx,
});
```

When disabled, dpi removes inherited values for these variables so nested dpi processes do not expose stale parent-session metadata.

## dpi Process Configuration

These variables are read by dpi itself:

| Variable | Description |
|----------|-------------|
| `DPI_CODING_AGENT_DIR` | Override the config directory; default is `~/.dpi/agent` |
| `DPI_CODING_AGENT_SESSION_DIR` | Override session storage; overridden by `--session-dir` |
| `DPI_PACKAGE_DIR` | Override the package directory, useful for Nix/Guix store paths |
| `DPI_OFFLINE` | Disable automatic startup network requests to `pi.dev`, including both latest-version checks and model catalog refreshes |
| `DPI_SKIP_VERSION_CHECK` | Disable the `pi.dev` latest-version check on interactive start (does not stop model catalog refreshes) |
| `DPI_SELF_UPDATE_COMMAND` | Command `dpi update` runs to update dpi itself, split on whitespace, with `{packageName}`, `{version}`, and `{installSpec}` placeholders. Takes precedence over the `selfUpdateCommand` setting. See [Custom update command](cli.md#custom-update-command) |
| `DPI_CODEMODE_MAX_WORKERS` | Maximum codemode workers alive at once across all sessions in the process; default `2`. Each worker's script may use up to 256 MB. Raise it when one process runs several sessions, such as in-process subagents. Further scripts wait for a free worker. See [Codemode](codemode.md) |
| `DPI_CACHE_RETENTION` | Set to `long` for extended provider prompt caching where supported |
| `DPI_SHARE_VIEWER_URL` | Override the base URL used by `/share` |
| `DPI_RADIUS_GATEWAY` | Override the Radius gateway origin used by `/bug` uploads |
| `DPI_CLEAR_ON_SHRINK` | Set to `1` to clear empty rows when rendered content shrinks; the `terminal.clearOnShrink` setting takes precedence. See [Settings](settings.md) |
| `DPI_HARDWARE_CURSOR` | Set to `1` to show the hardware cursor; see [Terminal setup](terminal-setup.md) |
| `DPI_CLIPBOARD_OSC52` | Set to `1` to also send copied text to the terminal with OSC 52 after the local clipboard write, as dpi does over SSH. Use it when a remote client reaches dpi without SSH variables, such as a multiplexer attached from another machine or a remote IDE daemon |
| `DPI_HYPERLINKS` | Override OSC 8 hyperlink detection with `1`, `0`, or `auto` |
| `DPI_PROGRAM_STATUS` | Override OSC 7501 program status detection: `1` always reports, `0` never reports; otherwise dpi reports only after the terminal confirms support. See [Terminal setup](terminal-setup.md#program-status) |
| `OSC7577_TOKEN` | Set by terminals that support OSC 7577 program resume, not by you. dpi reports how to resume the session and removes the variable from the environment of every process it starts. See [Terminal setup](terminal-setup.md#program-resume) |
| `DPI_IMAGE_PROTOCOL` | Override inline image detection with `kitty`, `iterm2`, `none`, or `auto` |
| `DPI_TRUE_COLOR` | Override truecolor detection with `1`, `0`, or `auto` |
| `DPI_TUI_ESC_TIMEOUT` | How long to wait after a lone ESC before treating it as Escape, in milliseconds; defaults to `100` over SSH and `10` otherwise. Increase if Alt-key input is misread as Escape |
| `VISUAL`, `EDITOR` | External editor fallback when `externalEditor` is unset |
| `HTTP_PROXY`, `HTTPS_PROXY` | Proxy outbound HTTP requests |

Provider credentials such as `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, and provider-specific configuration are listed in [Providers](providers.md#use-an-api-key-from-the-environment).
