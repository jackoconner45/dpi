# dpi — Different Pi Agent

dpi is a coding agent for the terminal, written in Rust. It is a port of [Pi](https://github.com/earendil-works/pi)
(MIT): the same agent loop, the same differential terminal renderer, the same tools and extension
model, reimplemented as one native binary. JavaScript extensions run in an embedded QuickJS, not in
Node, so there is no `node_modules`, no build step and no runtime dependency to install.

It keeps its own home — `~/.dpi` — so Pi and dpi can be installed side by side. On the first start
dpi copies your Pi configuration across (see [Migrating from Pi](#migrating-from-pi)).

- **One binary.** No Node, no npm, no lifecycle scripts.
- **The same behaviour.** Every module is verified against golden values recorded from the Pi
  implementation, so the terminal frames, the provider requests and the session files match.
- **Extensions in QuickJS.** Extensions are JavaScript (or TypeScript, with its types erased) that
  import `@dpi/*`.

## Install

dpi is distributed as a prebuilt Linux archive. It needs an x86-64 Linux with glibc, and nothing
else.

```sh
curl -fL -o dpi.tar.gz \
  https://github.com/jackoconner45/dpi/releases/download/v1.6.1/dpi-1.6.1-linux-x86_64.tar.gz
mkdir -p ~/.local/opt ~/.local/bin
tar -xzf dpi.tar.gz -C ~/.local/opt
ln -sf ~/.local/opt/dpi/dpi ~/.local/bin/dpi
dpi --version
```

The archive holds the binary, `README.md`, `docs/` and `examples/`; keep them together, because the
agent reads its own documentation from beside the executable. A symlink is fine: dpi resolves it.

Put `~/.local/bin` on your `PATH` if it is not already:

```sh
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.bashrc
```

To update, replace the directory and leave `~/.dpi` alone: it holds your configuration and sessions.

```sh
curl -fL -o dpi.tar.gz \
  https://github.com/jackoconner45/dpi/releases/latest/download/dpi-linux-x86_64.tar.gz
tar -xzf dpi.tar.gz -C ~/.local/opt
```

### From source

A Rust toolchain (1.85 or newer) and a C compiler are needed: the codemode sandbox builds QuickJS
from its C sources.

```sh
git clone https://github.com/jackoconner45/dpi
cd dpi
cargo build --release
./target/release/dpi --version
```

The build target directory is large; `target/debug` alone passes 6 GB. Use `cargo build --release`
for a binary you intend to run.

## First run

Start dpi in the directory you want it to work in:

```sh
cd ~/projects/thing
dpi
```

Give it a task, then connect a model with `/login` if you have not already. dpi reads:

| Where | What |
| --- | --- |
| `~/.dpi/agent/settings.json` | settings: theme, keybindings, default model, tools |
| `~/.dpi/agent/models.json` | custom providers and models |
| `~/.dpi/agent/auth.json` | credentials written by `/login` |
| `~/.dpi/agent/mcp.json` | MCP servers |
| `~/.dpi/agent/skills/`, `prompts/`, `themes/` | your skills, prompt templates and themes |
| `~/.dpi/agent/sessions/` | conversation transcripts |
| `<project>/.dpi/settings.json` | per-project settings, in a trusted project |
| `AGENTS.md` | project instructions, loaded into the system prompt |

Every path is documented in [docs/settings.md](docs/settings.md) and
[docs/environment-variables.md](docs/environment-variables.md). `DPI_CODING_AGENT_DIR` moves the
agent directory; `DPI_OFFLINE=1` (or `--offline`) disables every startup network call.

### Migrating from Pi

If `~/.pi/agent` exists and `~/.dpi/agent` does not, the first dpi start copies your profile:
settings, models, credentials, MCP servers, trust decisions, `AGENTS.md`, themes, tools, prompts,
skills, sessions and downloaded binaries. It reads `~/.pi` and never writes to it, and it runs once
— an existing `~/.dpi` is never touched. What it copied is recorded in
`~/.dpi/agent/migration.json` and printed before the first screen.

**Extensions are not copied.** Pi's extensions are TypeScript modules written for a Node runtime
(jiti, `node_modules`, `@earendil-works/pi-*` imports). dpi runs JavaScript in QuickJS and serves
`@dpi/*`, so those files would not load. Copying them would move a broken configuration into a fresh
home. Port the ones you need — usually a change to the import specifiers and to anything that
assumed a Node builtin — into `~/.dpi/agent/extensions/`. See
[docs/extensions.md](docs/extensions.md) for the API and the runtime's limits.

## Modes

| Command | What it does |
| --- | --- |
| `dpi` | the interactive terminal interface |
| `dpi -p "..."` | one turn, printed to stdout, then exit |
| `dpi --mode json -p "..."` | the same turn as a JSON event stream |
| `dpi --mode rpc` | a JSON-RPC loop on stdin/stdout, for editors and other programs |
| `dpi --export session.jsonl` | render a session to HTML |
| `dpi --list-models` | print the available models |
| `dpi auth`, `dpi mcp`, `dpi config`, `dpi install`, `dpi remove`, `dpi update`, `dpi list` | subcommands |

`dpi --help` is the authority for flags. The details live in [docs/cli.md](docs/cli.md),
[docs/usage.md](docs/usage.md), [docs/rpc.md](docs/rpc.md) and [docs/sdk.md](docs/sdk.md).

Common flags:

```sh
dpi --model anthropic/claude-sonnet-4-5        # one turn with a specific model
dpi --models sonnet:high,haiku:low            # models for Ctrl+P cycling
dpi --tools read,grep,find                    # a read-only session
dpi --no-extensions -p "why does this fail?"  # nothing loaded, just the model
```

## Extensions, skills, themes, packages

- **Extensions** are JavaScript modules that export a factory:

  ```js
  // ~/.dpi/agent/extensions/hello.js
  import { createBashTool } from "@dpi/coding-agent";

  export default function (dpi) {
    dpi.registerCommand("hello", {
      description: "Say hello",
      handler: async (_args, ctx) => ctx.ui.notify("hello from dpi"),
    });
  }
  ```

  dpi serves `@dpi/ai`, `@dpi/ai/compat`, `@dpi/ai/models`, `@dpi/ai/oauth`,
  `@dpi/ai/providers/all`, `@dpi/agent-core`, `@dpi/coding-agent`, `@dpi/tui`, a set of `node:`
  builtins, and a few npm packages (`yaml`, `typebox`, `typescript`). It does not resolve
  `node_modules`, bare Node builtins without the `node:` prefix, or `.node` addons. The full surface
  and the limits are in [docs/extensions.md](docs/extensions.md).

- **Skills** are markdown files with front matter in `~/.dpi/agent/skills/` (or a project's
  `.dpi/skills/`), loaded into the prompt when they match. See [docs/skills.md](docs/skills.md).

- **Prompt templates** and **themes** are markdown and JSON in the same directories, documented in
  [docs/prompt-templates.md](docs/prompt-templates.md) and [docs/themes.md](docs/themes.md).

- **Packages** bundle extensions, skills, themes and templates and install by name from npm or a git
  URL: `dpi install <source>`; see [docs/packages.md](docs/packages.md).

- **MCP servers** are configured in `~/.dpi/agent/mcp.json`, and their tools become agent tools. See
  [docs/mcp.md](docs/mcp.md).

- **Codemode** lets a model write JavaScript that calls your tools in the QuickJS sandbox; see
  [docs/codemode.md](docs/codemode.md).

## Documentation

The documents live in [docs/](docs/) and are also what the agent itself reads. Start with:

| Document | Contents |
| --- | --- |
| [docs/index.md](docs/index.md) | the index |
| [docs/quickstart.md](docs/quickstart.md) | a first session, step by step |
| [docs/usage.md](docs/usage.md) | the interactive interface |
| [docs/cli.md](docs/cli.md) | every command and flag |
| [docs/configuration.md](docs/configuration.md) | settings, project files, trust |
| [docs/settings.md](docs/settings.md) | every setting |
| [docs/environment-variables.md](docs/environment-variables.md) | every variable |
| [docs/models.md](docs/models.md), [docs/providers.md](docs/providers.md) | models and providers |
| [docs/extensions.md](docs/extensions.md) | writing extensions |
| [docs/sessions.md](docs/sessions.md), [docs/session-format.md](docs/session-format.md) | transcripts |
| [docs/compaction.md](docs/compaction.md) | long conversations |
| [docs/keybindings.md](docs/keybindings.md), [docs/themes.md](docs/themes.md) | the interface |
| [docs/security.md](docs/security.md) | what dpi can touch |
| [docs/containerization.md](docs/containerization.md) | running dpi inside a sandbox |

## What is not ported

dpi is a port, and it says where it differs rather than pretending. The gaps that matter to a user:

- **Cloud credential chains.** Vertex's application default credentials, Anthropic's workload
  identity federation and Bedrock's SSO/assume-role/instance-profile chain are not implemented.
  Explicit API keys, OAuth logins and static Bedrock keys work.
- **Extension-owned interface components.** `ctx.ui.custom` is answered as cancelled, so an
  extension that draws its own screen does nothing.
- **Pi's hosted services.** `/share` uploads a gist and `/bug` uploads to Pi's endpoint when it
  answers; the Radius gateway arm, the managed self-update through Pi's installer API and the
  Radius dynamic catalogue are not implemented.
- **Node-only extension facilities.** `node_modules` resolution, `.node` addons and CommonJS
  require of arbitrary packages are absent by design; see the extension document.

The authoritative list, per crate, is in the source: every deviation is stated at the line it
applies to, and `docs/` records the reasoning.

## Development

```sh
cargo build --workspace          # build everything
cargo test --workspace           # unit and oracle tests
cargo fmt --check
cargo clippy --workspace --all-targets
./tools/check-generated.sh       # generated tables match their generators
./tools/verify-oracles.sh        # every oracle actually compares
```

The oracles are recorded from the Pi implementation, so a failing oracle means dpi disagrees with
Pi. `tools/suites/*.mjs` record them, `tools/gen-golden.mjs <suite> <out.json>` regenerates one, and
`tools/brand.mjs` holds the brand substitution that a recording passes through. The parity harness
under `tools/parity/` drives both binaries in tmux and diffs frames, stdout and stderr.

`chord` (an object runtime) and the Pi applications built on it are outside this port's scope. They
build and test with the rest of the workspace and are not part of the `dpi` binary.

## Licence

dpi is MIT, like Pi. The vendored assets keep their own licences: `highlight.js` (BSD-3) under
`crates/dpi-coding-agent/assets/`, and the Unicode data files under `tools/data/`.
