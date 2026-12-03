# dpi Packages

dpi packages install and distribute extensions, skills, prompt templates, and themes as one unit. Use a package when a customization should be shared through npm or git, or when several resources belong together.

A package is an ordinary directory or npm package. It can expose conventional resource directories, declare explicit paths under the `dpi` key in `package.json`, and carry its own runtime dependencies.

## Install and manage packages

Install from npm, git, or a local path:

```bash
dpi install npm:@example/dpi-tools@1.0.0
dpi install git:github.com/example/dpi-tools@v1
dpi install ./local-package
```

`dpi list` shows configured packages. Use `dpi remove <source>` to remove one and `dpi update --extensions` to reconcile package installations. See [Command Line](cli.md#package-commands) for every package command and option.

If a configured package fails to install at startup, for example because npm cannot reach the registry, dpi warns about it, skips that package's resources, and keeps running. dpi tries to install it again on the next start or `/reload`. `dpi install` and `dpi update --extensions` still report the failure and exit non-zero.

Personal installs are written to `~/.dpi/agent/settings.json`. Add `--local` or `-l` to write the package declaration to `.dpi/settings.json`. dpi reads declarations from that file only after project trust is granted.

Project packages are installed and loaded only after project trust is resolved. Packages can execute extension code and can include skills that instruct the model to run programs. Review third-party package source before installing it. Review project package declarations before granting project trust.

Use `--extension` or `-e` to try a package for one invocation without adding it to settings:

```bash
dpi -e npm:@example/dpi-tools
```

dpi caches `-e` packages under `~/.dpi/agent/tmp/extensions/` and checks them on every start and `/reload`. An npm package is reinstalled when the registry has a newer version that matches the specification. A version pinned to an exact number, such as `@1.2.3`, is not checked. A git package is fetched and reset to the remote branch or ref. A ref that is a commit hash already checked out is not fetched. If the check fails or offline mode is on, dpi loads the cached copy.

## Choose a source

| Source | Example | Behavior |
|---|---|---|
| npm | `npm:@example/dpi-tools@1.0.0` | Installed under the dpi npm directory |
| git | `git:github.com/example/dpi-tools@v1` | Cloned and reconciled to the selected ref |
| URL | `https://github.com/example/dpi-tools` | Treated as a git source |
| Local | `./dpi-tools` | Loaded from the resolved path without copying |

Versioned npm specifications are pinned. Git tags and commits are also pinned; package updates reconcile the checkout but do not move a configured ref.

Relative local paths resolve from the settings file that contains them. A file path loads one extension. A directory follows normal package discovery rules.

## Create a package

The simplest package uses conventional directories:

```text
my-dpi-package/
├── package.json
├── extensions/
├── skills/
├── prompts/
└── themes/
```

Without a `dpi` manifest, dpi discovers TypeScript and JavaScript extensions, skill directories, Markdown prompts, and JSON themes from those directories.

Use an explicit manifest when resources live elsewhere or need filtering:

```json
{
  "name": "my-dpi-package",
  "keywords": ["dpi-package"],
  "dpi": {
    "extensions": ["./src/extension.ts"],
    "skills": ["./resources/skills"],
    "prompts": ["./resources/prompts/*.md"],
    "themes": ["./resources/themes/*.json"]
  }
}
```

Paths are relative to the package root. Arrays accept glob patterns and exclusions. List dot-prefixed or symlinked resource roots directly when traversal through a glob would not discover them.

The `dpi-package` keyword makes an npm package eligible for discovery in Pi's package gallery at [pi.dev/packages](https://pi.dev/packages), which dpi installs from by name; dpi has no gallery of its own. Optional `dpi.image` and `dpi.video` fields add gallery previews.

## Show a changelog

After a package update, dpi can show what changed. On the next fresh launch, dpi reads the package changelog and shows entries newer than the last seen version under "Extension Updates", the same way it shows its own changelog. The first time dpi sees a package, it records the version without showing anything.

This applies to packages that load at least one extension. Packages that only provide skills, prompt templates, or themes do not show a changelog.

By default dpi reads `CHANGELOG.md` from the package root. Point `dpi.changelogPath` at another file inside the package, or set it to `""` to disable the changelog:

```json
{
  "name": "my-dpi-package",
  "version": "1.2.0",
  "dpi": {
    "changelogPath": "./docs/CHANGELOG.md"
  }
}
```

Use version headings in the same format as dpi's changelog, such as `## [1.2.0]` or `## 1.2.0 - 2026-01-01`. Entries are matched against the `version` field in `package.json`, so a git package only shows a changelog when that field increases. The `collapseChangelog` setting condenses the section to one line per package, such as `Updated my-dpi-package to v1.2.0.` Unlike dpi's own changelog, `/changelog` does not show package changelogs, so read the package's changelog file or repository for details.

## Declare dependencies

Put runtime packages imported by extensions in `dependencies`. The package manager fetches them when
it installs an npm or git source, so the tree on disk is complete.

**This build does not resolve them at run time.** Extensions are linked by the QuickJS module loader,
which answers a fixed set of specifiers (the `@dpi/*` surface, `node:` builtins, `yaml`, `typebox`,
`typescript`) and never walks `node_modules`. A package whose extension imports anything else
installs, then fails to load with "is not a module this build serves". See
[Extensions](extensions.md#the-runtime-this-build-provides) for the list.

dpi supplies these packages to extensions and skills:

- `@dpi/ai`
- `@dpi/agent-core`
- `@dpi/coding-agent`
- `@dpi/tui`
- `typebox`

Declare the host-provided packages listed above in `peerDependencies` with a `"*"` range and do not bundle them. dpi suppresses automatic peer installation for managed npm packages and git packages installed with npm, pnpm, or Bun. Local packages are not installed or modified, so their dependency tree remains the package author's responsibility.

Do not list host-provided packages in `dependencies`. A physical copy can bypass dpi's extension module mapping in compiled ESM and create duplicate classes, registries, and initialization work. dpi reports an extension warning when it detects this manifest configuration. Other dpi packages used as dependencies must be included in the published tarball and referenced through their `node_modules` resource paths.

Installed packages load with separate module roots. Do not rely on two packages sharing one dependency instance or one package resolving another package’s undeclared dependency.

## Select package resources

The object form in settings narrows which resources load from a package:

```json
{
  "packages": [
    {
      "source": "npm:@example/dpi-tools",
      "extensions": ["extensions/*.ts", "!extensions/legacy.ts"],
      "skills": [],
      "prompts": ["prompts/review.md"]
    }
  ]
}
```

For each resource type:

- Omit the property to load everything allowed by the package.
- Use `[]` to load none of that type.
- Use `!pattern` to exclude glob matches.
- Use `+path` to include one exact allowed path.
- Use `-path` to exclude one exact path.

Filters narrow the package manifest. They do not expose resources that the package itself did not declare.

Run `dpi config` to enable or disable discovered resources and dpi's built-in extensions. It starts with personal configuration; press Tab to switch scope, or run `dpi config --local` to start with project overrides.

## Understand scope and identity

The same package can appear in personal and project settings. A project entry normally replaces the personal entry. With `autoload: false`, the project entry instead acts as a filtering delta over the personal package.

dpi identifies npm packages by package name, git packages by repository URL without the ref, and local packages by resolved absolute path. This prevents the same package from loading twice through equivalent declarations.

Use [Extensions](extensions.md), [Skills](skills.md), [Prompt Templates](prompt-templates.md), and [Themes](themes.md) to design each resource before packaging it.
