# Quickstart

dpi runs in your terminal and works with files on your machine. To use it, you need access to a model through a supported provider. This can be a subscription, an API key, or a local model.

For native Windows setup, read [Windows Setup](windows.md). For Android, read [Termux Setup](termux.md).

## 1. Install dpi

dpi ships as a prebuilt Linux archive on GitHub. It needs an x86-64 Linux with glibc and nothing
else — no Node, no npm, no build step.

```bash
curl -fL -o dpi.tar.gz \
  https://github.com/jackoconner45/dpi/releases/download/v1.6.1/dpi-1.6.1-linux-x86_64.tar.gz
mkdir -p ~/.local/opt ~/.local/bin
tar -xzf dpi.tar.gz -C ~/.local/opt
ln -sf ~/.local/opt/dpi/dpi ~/.local/bin/dpi
```

Keep the archive's contents together: dpi reads its own documentation from beside the executable,
and a symlink is resolved to the directory the archive was extracted into. Put `~/.local/bin` on
your `PATH` if it is not already.

On another platform, build it from source (a Rust toolchain and a C compiler are needed, because the
codemode sandbox builds QuickJS):

```bash
git clone https://github.com/jackoconner45/dpi
cd dpi
cargo build --release
./target/release/dpi --version
```

Native Windows and Android are not supported by a prebuilt archive; see [Windows
Setup](windows.md) and [Termux Setup](termux.md) for what works there.

Verify the installation:

```bash
dpi --version
```

## 2. Start dpi

Change to the folder you want dpi to work with, then start it:

```bash
cd /path/to/folder
dpi
```

The working folder helps dpi discover relevant files, instructions, and configuration. dpi also uses it to group saved sessions.

<p align="center"><img src="images/interactive-mode.png" alt="dpi running in a terminal with a conversation, input editor, and status footer" width="750"></p>

The interface shows your conversation, an editor for prompts and commands, and a footer with the current folder, model, and session status. See [Use dpi in the terminal](usage.md) to learn how to add files, run commands, direct ongoing work, and manage results.

## 3. Choose a model

A **model** generates dpi's responses. A **provider** is the service or account dpi uses to access that model.

In dpi, run:

```text
/login
```

Choose a provider, then follow the prompts to use a subscription or store an API key. Run `/model` afterward if you want to select a different available model.

See [Choose a model and provider](models.md) for supported providers, environment-variable authentication, local models, and custom endpoints.

## 4. Give dpi a task

dpi shows each file read, search, command, and edit it performs. It does not ask before every tool call.

Enter a task that matches your work, for example:

```text
Summarize @meeting-notes.md and save the action items to action-items.md.
```

```text
Explain how this repository is structured and how to run its checks.
```

```text
Compare @previous.csv with @current.csv and summarize the important changes.
```

Type `@` in the editor to search for a file instead of entering its full path. When dpi finishes, review its response and any changed files. Use version control or backups for important work. For untrusted or unattended work, use a container or another sandbox. See [Security](security.md).

## Continue later

dpi saves sessions automatically. Exit dpi, then resume the most recent session for the same working folder with:

```bash
dpi --continue
```

Use `/resume` to choose another saved session. See [Continue or branch a session](sessions.md) for session naming, branching, compaction, export, and sharing.

## Next steps

- [Use dpi interactively](usage.md) to learn input, commands, shortcuts, and queued messages.
- [Add instructions](configuration.md#context-files) that dpi should follow whenever it works in a folder.
- [Choose a model and provider](models.md).

### Choose how to customize dpi

Start with the least powerful mechanism that meets your need:

| Need | Start with |
|---|---|
| Give dpi persistent instructions for a folder | [`AGENTS.md`](configuration.md#context-files) |
| Reuse a prompt from the `/` menu | [Prompt template](prompt-templates.md) |
| Add task-specific instructions and supporting files | [Skill](skills.md) |
| Add executable tools, commands, or event handlers | [Extension](extensions.md) |
| Build a custom terminal component | [Terminal UI](tui.md) |
| Connect an unsupported model service | [Custom provider](custom-provider.md) |
| Install or distribute several resources | [dpi package](packages.md) |

## Uninstall dpi

Remove the directory you extracted and the symlink that points at it:

```bash
rm ~/.local/bin/dpi
rm -rf ~/.local/opt/dpi
```

If you built from source, delete the checkout and the binary you copied out of it.

None of these methods removes configuration, credentials, sessions, or installed packages from
`~/.dpi/agent/`.
