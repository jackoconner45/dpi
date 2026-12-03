# Run dpi in an isolated environment

Use an isolated environment to limit the files, credentials, processes, and network services that generated commands can access or affect.

You can isolate the complete dpi process or keep dpi on the host and route selected tools into an isolated environment.

## Choose an isolation method

| Method | Where dpi runs | What is isolated | Credential handling | Best for |
|---|---|---|---|---|
| Plain Docker | Container | dpi, built-in tools, `!` commands, and extensions | Credentials passed into the container | A straightforward local container boundary |
| Docker Sandboxes | Managed sandbox | dpi, built-in tools, `!` commands, and extensions | Provider credentials remain on the host and are substituted by the proxy | Managed local isolation without exposing the real provider key |
| OpenShell | Local or remote sandbox | dpi, built-in tools, `!` commands, and extensions | Policy-controlled credentials and inference routing | Filesystem, process, network, and credential policies |
| Gondolin extension | Host | Built-in tools and `!` commands | Stored dpi credentials remain on the host, but commands inherit host environment variables | A local micro-VM for tool execution while retaining the host interface |

The method changes where extensions run. When the complete dpi process runs inside an isolated environment, its extensions run there too. When host dpi delegates built-in tools through Gondolin, other extension tools still run on the host unless they also delegate their work.

## Decide what dpi can access

An isolated process can still affect resources you expose to it:

- A read-write host mount lets dpi modify those host files.
- Mounting `~/.dpi/agent` exposes your dpi credentials, settings, extensions, and sessions.
- Environment variables passed into a container are available to processes inside it.
- Network access may allow code or tool output to leave the environment.
- Tool-only isolation does not constrain the host dpi process or extension tools that do not use the isolated backend.

Expose only the working folder, credentials, and network destinations needed for the task. Use read-only mounts or copy files into and out of the environment when you do not want writes to affect the host.

## Run dpi in plain Docker

Plain Docker provides the simplest whole-process container boundary.

### Build the image

Create `Dockerfile.dpi`:

```dockerfile
FROM node:24-bookworm-slim

RUN apt-get update \
  && apt-get install -y --no-install-recommends bash ca-certificates git ripgrep \
  && rm -rf /var/lib/apt/lists/*
RUN set -eux; \
    curl -fL -o /tmp/dpi.tar.gz \
      https://github.com/jackoconner45/dpi/releases/download/v1.6.1/dpi-1.6.1-linux-x86_64.tar.gz; \
    mkdir -p /opt/dpi; \
    tar -xzf /tmp/dpi.tar.gz -C /opt/dpi; \
    ln -s /opt/dpi/dpi /usr/local/bin/dpi; \
    rm /tmp/dpi.tar.gz

WORKDIR /workspace
ENTRYPOINT ["dpi"]
```

Build it from the directory containing the file:

```bash
docker build -t dpi-sandbox -f Dockerfile.dpi .
```

### Start dpi

From the working folder you want dpi to access, run:

```bash
docker run --rm -it \
  -e ANTHROPIC_API_KEY \
  -v "$PWD:/workspace" \
  -v dpi-agent-home:/root/.dpi/agent \
  dpi-sandbox
```

Replace `ANTHROPIC_API_KEY` with the credential required by your provider. The named `dpi-agent-home` volume keeps container-local settings, credentials, and sessions between runs.

Do not mount the host's `~/.dpi/agent` unless the container should have access to your host dpi configuration and credentials.

### Verify the workspace

Inside dpi, run:

```text
!pwd
```

The command should report `/workspace`. Changes under `/workspace` write through to the mounted host folder. Remove the bind mount or use a read-only mount when that is not acceptable.

## Run dpi with Docker Sandboxes

[Docker Sandboxes](https://docs.docker.com/ai/sandboxes/) runs the complete dpi process inside a managed sandbox. Its proxy can keep the real provider credential on the host and substitute it when requests leave the sandbox.

Configure credentials before creating the sandbox. Do not run `/login` inside the sandbox because that writes a real credential into it.

### Use a Claude Pro or Max token

Generate the token with `claude setup-token` on a machine with Claude Code. If an `anthropic` secret is already configured, remove it first so the proxy does not add an API-key header alongside the bearer token:

```bash
sbx secret rm anthropic

sbx secret set-custom \
  --host api.anthropic.com \
  --env ANTHROPIC_OAUTH_TOKEN \
  --placeholder 'sk-ant-oat01-{rand}'
```

`sbx secret set-custom` reads the real token from standard input. The sandbox receives an OAuth-shaped placeholder, which the proxy replaces only for requests to the configured host.

For an Anthropic API key, use `sbx secret set anthropic` instead.

### Start dpi

Run this from the working folder you want mounted:

```bash
sbx run --kit "docker.io/sbx/dpi-kit:latest" dpi
```

For an existing sandbox, run dpi non-interactively with:

```bash
sbx exec <sandbox-name> -- dpi -p "list the failing tests"
```

See the [dpi kit documentation](https://github.com/docker/sbx-kits-contrib/tree/main/dpi) for other providers, troubleshooting, and image pinning.

## Run dpi with OpenShell

[NVIDIA OpenShell](https://docs.nvidia.com/openshell/about/overview) provides local or remote sandboxes with filesystem, process, network, credential, and inference policies.

### Select a gateway

Every sandbox requires an active gateway:

```bash
openshell gateway add <gateway-url> --name <name>
openshell gateway select <name>
```

### Create the sandbox

```bash
openshell sandbox create --name dpi-sandbox --from dpi -- dpi
```

dpi, its built-in tools, `!` commands, and extension tools run inside the OpenShell boundary.

### Transfer files to a remote sandbox

A remote gateway does not bind-mount your host working folder. Clone the repository inside the sandbox or transfer files explicitly:

```bash
openshell sandbox upload dpi-sandbox ./working-folder /workspace
openshell sandbox download dpi-sandbox /workspace/working-folder ./working-folder-out
```

OpenShell inference routing can keep raw model credentials outside the sandbox. When configured, point dpi at the corresponding OpenAI-compatible or Anthropic-compatible endpoint exposed by the gateway.

## Route tools through Gondolin

[Gondolin](https://github.com/earendil-works/gondolin) is a local Linux micro-VM. Its example extension keeps the dpi process and file-based provider credentials on the host while routing the built-in tools and user `!` commands into the VM.

Commands inside the VM inherit the host process environment. Provider keys supplied through environment variables can therefore be visible inside the VM. Do not use this pattern as a credential boundary unless you remove sensitive variables or change the extension's environment handling.

Gondolin requires Node.js 23.6 or newer and QEMU installed through your operating-system package
manager.

**This extension does not run under dpi.** Its imports are fine — dpi resolves `node:` builtins and
walks `node_modules` like Node does — but the Gondolin npm package drives QEMU through a native
`.node` addon, and dpi's QuickJS loader cannot load a native addon (see
[Extensions](extensions.md)). Use it with Pi, or run dpi inside a container for the same boundary —
that is what the sections above are for.

The extension is kept in [examples/extensions/gondolin](../examples/extensions/gondolin) as the
reference for what a port would have to do.

### Running it

There is no working invocation under this build: the extension needs a native addon, so
`dpi -e .../gondolin` fails to load before it can mount anything. The example is kept as the
reference for the layout and the tools it would override — `read`, `write`, `edit`, `bash`, `grep`,
`find` and `ls` — not as a command to run. For the same isolation today, use one of the container or
OpenShell patterns above.

Other extension tools still run on the host unless they explicitly delegate their operations. Review the [Gondolin example](../examples/extensions/gondolin/) before adding tools that could bypass the VM boundary.
