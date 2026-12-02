// Golden values for `packages/coding-agent/src/migrations.ts`.
//
// Every migration is filesystem work, so the only faithful expectation is what the original leaves
// behind. Each case builds a temporary agent directory (and, for the project half, a temporary cwd),
// points `PI_CODING_AGENT_DIR` at it, runs the real `runMigrations(cwd)`, and records:
//
//   * `printed` - the lines the function wrote to `console.log`, with the temporary root replaced by
//     `{root}`, in order (chalk's colour is stripped by the non-TTY writer, so this is the text);
//   * `tree` - every file under the agent dir and the project dir afterwards, as
//     `path -> { text }` or `{ bytes }`, plus `mode` for the credential file (which the original
//     writes `0o600`), relative to the case root and sorted;
//   * `authProviders` and `deprecationWarnings` - the two members `runMigrations` returns.
//
// The two exported single migrations (`migrateAuthToAuthJson`, `migrateSessionsFromAgentRoot`) are also
// driven directly, once with a pre-existing `auth.json` and once without, because "already migrated"
// is a branch of its own.
//
// Usage: node --conditions=source tools/suites/coding_agent_migrations.mjs \
//   > crates/dpi-coding-agent/tests/fixtures/coding_agent_migrations.json

import { registerHooks } from "node:module";
import {
  chmodSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, relative, sep } from "node:path";

// The workspace packages ship `dist/`, which a source checkout does not have.
registerHooks({
  resolve(specifier, context, nextResolve) {
    const map = {
      "@earendil-works/pi-schema": "packages/schema/src/index.ts",
      "@earendil-works/pi-schema/formats": "packages/schema/src/formats/index.ts",
      "@earendil-works/pi-telemetry": "packages/telemetry/src/index.ts",
      "@earendil-works/pi-tui": "packages/tui/src/index.ts",
      "@earendil-works/pi-ai": "packages/ai/src/index.ts",
      "@earendil-works/pi-agent-core": "packages/agent/src/index.ts",
    };
    if (map[specifier]) {
      return { url: `file:///home/malachi/pi/${map[specifier]}`, shortCircuit: true };
    }
    if (specifier.startsWith("@earendil-works/pi-ai/")) {
      const sub = specifier.slice("@earendil-works/pi-ai/".length);
      return { url: `file:///home/malachi/pi/packages/ai/src/${sub}.ts`, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
});

const migrations = await import(
  "/home/malachi/pi/packages/coding-agent/src/migrations.ts"
);

const CASES = [];
function record(name, build, run) {
  CASES.push({ name, build, run });
}

/** Write `<root>/<path>` with text or bytes, creating parents. */
function put(root, path, content) {
  const full = join(root, path);
  mkdirSync(join(full, ".."), { recursive: true });
  writeFileSync(full, content);
}

function json(value) {
  return JSON.stringify(value, null, 2);
}

function header(cwd, id = "s1") {
  return JSON.stringify({ type: "session", version: 3, id, timestamp: "2026-01-01T00:00:00.000Z", cwd });
}

record(
  "empty",
  () => {},
  ({ agent, project }) => migrations.runMigrations(project),
);

record(
  "oauthOnly",
  (root) => {
    put(root, "agent/oauth.json", json({ anthropic: { access: "a", refresh: "r", expires: 1 }, openai: { access: "b" } }));
  },
  ({ agent, project }) => migrations.runMigrations(project),
);

record(
  "apiKeysAndOauthConflict",
  (root) => {
    put(root, "agent/oauth.json", json({ anthropic: { access: "a" } }));
    put(
      root,
      "agent/settings.json",
      json({ theme: "dark", apiKeys: { anthropic: "sk-anthropic", groq: "sk-groq" }, nested: { keep: true } }),
    );
  },
  ({ agent, project }) => migrations.runMigrations(project),
);

record(
  "authAlreadyPresent",
  (root) => {
    put(root, "agent/oauth.json", json({ anthropic: { access: "a" } }));
    put(root, "agent/auth.json", json({ anthropic: { type: "api_key", key: "existing" } }));
  },
  ({ agent, project }) => migrations.runMigrations(project),
);

record(
  "malformedFiles",
  (root) => {
    put(root, "agent/oauth.json", "{not json");
    put(root, "agent/settings.json", "[]");
  },
  ({ agent, project }) => migrations.runMigrations(project),
);

record(
  "sessionsFromAgentRoot",
  (root) => {
    put(root, "agent/a.jsonl", `${header("/work/alpha")}\n`);
    put(root, "agent/b.jsonl", `${header("/work/beta", "s2")}\n`);
    put(root, "agent/not-a-session.jsonl", `${JSON.stringify({ type: "message" })}\n`);
    put(root, "agent/blank.jsonl", "\n");
  },
  ({ agent, project }) => migrations.runMigrations(project),
);

record(
  "commandsAndDeprecatedDirs",
  (root) => {
    put(root, "agent/commands/one.md", "global command");
    put(root, "project/.pi/commands/two.md", "project command");
    put(root, "agent/hooks/h.ts", "hook");
    put(root, "agent/tools/fd", "binary");
    put(root, "agent/tools/rg", "binary");
    put(root, "agent/tools/.DS_Store", "noise");
    put(root, "project/.pi/tools/custom-tool.ts", "custom");
  },
  ({ agent, project }) => migrations.runMigrations(project),
);

record(
  "toolsToBin",
  (root) => {
    put(root, "agent/tools/fd", "fd-binary");
    put(root, "agent/tools/rg.exe", "rg-binary");
    put(root, "agent/tools/unrelated", "keep");
  },
  ({ agent, project }) => migrations.runMigrations(project),
);

record(
  "toolsToBinTargetExists",
  (root) => {
    put(root, "agent/tools/fd", "stale");
    put(root, "agent/bin/fd", "current");
  },
  ({ agent, project }) => migrations.runMigrations(project),
);

record(
  "keybindingsLegacyNames",
  (root) => {
    put(root, "agent/keybindings.json", json({ submit: "enter", interrupt: "escape" }));
  },
  ({ agent, project }) => migrations.runMigrations(project),
);

record(
  "promptsAlreadyPresent",
  (root) => {
    put(root, "agent/commands/one.md", "old");
    put(root, "agent/prompts/one.md", "new");
  },
  ({ agent, project }) => migrations.runMigrations(project),
);

record(
  "directAuthMigrateIsIdempotent",
  (root) => {
    put(root, "agent/oauth.json", json({ radius: { access: "r" } }));
  },
  ({ agent }) => {
    const first = migrations.migrateAuthToAuthJson();
    const second = migrations.migrateAuthToAuthJson();
    return { migratedAuthProviders: [...first, ...second] };
  },
);

record(
  "directSessionMigrateIsIdempotent",
  (root) => {
    put(root, "agent/c.jsonl", `${header("/work/gamma")}\n`);
  },
  ({ agent }) => {
    migrations.migrateSessionsFromAgentRoot();
    migrations.migrateSessionsFromAgentRoot();
    return {};
  },
);

/** Every file under `dir`, relative to `root`, sorted, with its content and mode. */
function snapshot(root, dir) {
  const out = [];
  const walk = (current) => {
    let entries;
    try {
      entries = readdirSync(current, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))) {
      const full = join(current, entry.name);
      if (entry.isDirectory()) {
        walk(full);
        continue;
      }
      const mode = statSync(full).mode & 0o777;
      const rel = relative(root, full).split(sep).join("/");
      let text = null;
      try {
        text = readFileSync(full, "utf-8");
      } catch {
        text = null;
      }
      out.push(text === null ? { path: rel, bytes: readFileSync(full).length, mode } : { path: rel, text, mode });
    }
  };
  walk(dir);
  return out;
}

const results = [];

for (const testCase of CASES) {
  const root = mkdtempSync(join(tmpdir(), "pi-migrations-"));
  const agent = join(root, "agent");
  const project = join(root, "project");
  mkdirSync(agent, { recursive: true });
  mkdirSync(project, { recursive: true });
  testCase.build(root);

  const previousAgentDir = process.env.PI_CODING_AGENT_DIR;
  const previousHome = process.env.HOME;
  process.env.PI_CODING_AGENT_DIR = agent;
  process.env.HOME = join(root, "home");

  const printed = [];
  const originalLog = console.log;
  console.log = (...args) => {
    printed.push(args.join(" ").split(root).join("{root}"));
  };

  let returned;
  try {
    returned = testCase.run({ agent, project }) ?? {};
  } finally {
    console.log = originalLog;
    if (previousAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
    else process.env.PI_CODING_AGENT_DIR = previousAgentDir;
    if (previousHome === undefined) delete process.env.HOME;
    else process.env.HOME = previousHome;
  }

  results.push({
    name: testCase.name,
    printed,
    authProviders: returned.migratedAuthProviders ?? [],
    deprecationWarnings: returned.deprecationWarnings ?? [],
    agentTree: snapshot(root, agent),
    projectTree: snapshot(root, project),
    rootTree: snapshot(root, root)
      .map((entry) => ({ ...entry, path: entry.path }))
      .filter((entry) => !entry.path.startsWith("agent/") && !entry.path.startsWith("project/") && !entry.path.startsWith("home/")),
  });

  chmodSync(root, 0o755);
  rmSync(root, { recursive: true, force: true });
}

process.stdout.write(JSON.stringify({ cases: results }, null, 1));
