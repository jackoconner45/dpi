// Golden values for `packages/coding-agent/src/core/export-html/` (the HTML session export).
//
// The document is a substituted template: ~200 KB of vendored markdown/highlight bundles plus the
// session as base64 JSON. Comparing it inline would put that bundle in every fixture, so each case
// records instead:
//
//   * `sha256` and `length` of the produced file - a one-byte difference anywhere in the document
//     (a theme variable, a substitute that did not happen, the payload's JSON text) changes the hash;
//   * `themeVars` - the `--token: value;` block lifted out of the inlined CSS, so a failure names the
//     variable that moved rather than only the hash;
//   * `payload` - the base64 session data, decoded, so the recorded session document is reviewable;
//   * `outputName` - the file name the export derived when no path was given;
//   * `error` - the message a refused export throws.
//
// Two entry points are driven: `exportFromFile` (the CLI path) and `exportSessionToHtml` with a live
// state and a custom tool renderer (the `/export` path), which is what exercises `preRenderCustomTools`.
//
// Usage: node --conditions=source tools/suites/coding_agent_export_html.mjs \
//   > crates/dpi-coding-agent/tests/fixtures/coding_agent_export_html.json

import { registerHooks } from "node:module";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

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

const html = await import("/home/malachi/pi/packages/coding-agent/src/core/export-html/index.ts");
const { SessionManager } = await import(
  "/home/malachi/pi/packages/coding-agent/src/core/session-manager.ts"
);

const root = mkdtempSync(join(tmpdir(), "pi-export-"));
mkdirSync(join(root, "out"), { recursive: true });

/** A session file with a header, a user message, an assistant tool call, a result and an answer. */
function sessionFile(name, { cwd = "/work/export", custom = false } = {}) {
  const dir = join(root, name);
  mkdirSync(dir, { recursive: true });
  const lines = [
    {
      type: "session",
      version: 3,
      id: `session-${name}`,
      timestamp: "2026-01-02T03:04:05.000Z",
      cwd,
    },
    {
      type: "message",
      id: "e1",
      parentId: null,
      timestamp: "2026-01-02T03:04:06.000Z",
      message: { role: "user", content: "show me the file", timestamp: 1 },
    },
    {
      type: "message",
      id: "e2",
      parentId: "e1",
      timestamp: "2026-01-02T03:04:07.000Z",
      message: {
        role: "assistant",
        content: [
          { type: "text", text: "Reading it." },
          {
            type: "toolCall",
            id: "call-1",
            name: custom ? "custom_tool" : "read",
            arguments: { path: "/work/export/notes.txt" },
          },
        ],
        timestamp: 2,
      },
    },
    {
      type: "message",
      id: "e3",
      parentId: "e2",
      timestamp: "2026-01-02T03:04:08.000Z",
      message: {
        role: "toolResult",
        toolCallId: "call-1",
        toolName: custom ? "custom_tool" : "read",
        content: [{ type: "text", text: "hello from the file" }],
        details: { lines: 1 },
        isError: false,
        timestamp: 3,
      },
    },
    {
      type: "message",
      id: "e4",
      parentId: "e3",
      timestamp: "2026-01-02T03:04:09.000Z",
      message: { role: "assistant", content: [{ type: "text", text: "It says hello." }], timestamp: 4 },
    },
  ];
  const path = join(dir, `${name}.jsonl`);
  const text = `${lines.map((line) => JSON.stringify(line)).join("\n")}\n`;
  writeFileSync(path, text);
  // The exact bytes the export was given, so the port replays the same file rather than rebuilding it.
  sessionTexts.set(path, text);
  return path;
}

function digest(text) {
  return createHash("sha256").update(text).digest("hex");
}

/** The `--token: value;` declarations the inlined CSS carries. */
function themeVars(document) {
  const vars = [];
  for (const match of document.matchAll(/--[A-Za-z0-9_-]+:\s*[^;]+;/g)) {
    vars.push(match[0]);
  }
  return vars;
}

/** The session payload the document embeds, decoded. */
function payload(document) {
  const match = document.match(/<script id="session-data" type="application\/json">([^<]+)<\/script>/);
  if (!match) return null;
  return Buffer.from(match[1], "base64").toString("utf-8");
}

const cases = [];
const sessionTexts = new Map();
const themeVarOrder = [];

/**
 * The document with the inlined theme declarations sorted by name.
 *
 * The port's theme colours are a `BTreeMap`, so its declaration block is sorted; the original's follows
 * the theme JSON document's order. Every declaration is compared by name and value, and this hash
 * compares every other byte of the document, so only the order inside the block is relaxed. Both sides
 * apply the same rule: find the one contiguous run of lines that are `--name: value;` declarations and
 * sort that run.
 */
function sortThemeVars(document) {
  const isDeclaration = (line) => /^--[A-Za-z0-9_-]+:\s.*;$/.test(line.trim());
  const lines = document.split("\n");
  let start = -1;
  let end = -1;
  for (let index = 0; index < lines.length; index += 1) {
    if (isDeclaration(lines[index])) {
      if (start === -1) start = index;
      end = index;
    } else if (start !== -1) {
      break;
    }
  }
  if (start === -1) return document;
  const block = lines.slice(start, end + 1).map((line) => line.trim());
  block.sort();
  const indent = lines[start].slice(0, lines[start].length - lines[start].trimStart().length);
  return [...lines.slice(0, start), ...block.map((line) => indent + line), ...lines.slice(end + 1)].join("\n");
}

/** The declarations as name -> value, so a moved value is named rather than only hashed. */
function varsByName(document) {
  const out = {};
  for (const match of document.matchAll(/--([A-Za-z0-9_-]+):\s*([^;]+);/g)) {
    out[match[1]] = match[2];
  }
  return out;
}

async function record(name, run) {
  try {
    const output = await run();
    if (output instanceof Error) {
      cases.push({ name, error: output.message.split(root).join("{root}") });
      return;
    }
    const document = readFileSync(output.path, "utf-8");
    themeVarOrder.push(themeVars(document).length);
    cases.push({
      name,
      outputName: output.path.split("/").pop(),
      length: document.length,
      sha256: digest(document),
      sha256SortedThemeVars: digest(sortThemeVars(document)),
      themeVars: varsByName(document),
      payload: payload(document),
      sessionText: output.sessionText ?? null,
    });
  } catch (error) {
    cases.push({ name, error: String(error.message ?? error).split(root).join("{root}") });
  }
}

for (const theme of ["dark", "light"]) {
  await record(`fromFile_${theme}`, async () => {
    const input = sessionFile(`plain-${theme}`);
    const outputPath = join(root, "out", `plain-${theme}.html`);
    const written = await html.exportFromFile(input, { outputPath, themeName: theme });
    return { path: written, sessionText: sessionTexts.get(input) };
  });
}

await record("fromFile_defaultName", async () => {
  const input = sessionFile("defaultname");
  const previous = process.cwd();
  process.chdir(join(root, "out"));
  try {
    const written = await html.exportFromFile(input, { themeName: "dark" });
    // The derived name is relative to the working directory the export ran in.
    return { path: join(join(root, "out"), written.split("/").pop()), sessionText: sessionTexts.get(input) };
  } finally {
    process.chdir(previous);
  }
});

await record("missingFile", async () => {
  await html.exportFromFile(join(root, "nope.jsonl"), { themeName: "dark" });
  return { path: join(root, "out", "never.html") };
});

await record("inMemorySession", async () => {
  const sm = SessionManager.inMemory("/work/export");
  await html.exportSessionToHtml(sm, undefined, { themeName: "dark" });
  return { path: join(root, "out", "never.html") };
});

await record("customTools_preRendered", async () => {
  const input = sessionFile("custom", { custom: true });
  const sm = SessionManager.open(input);
  const renderer = {
    renderCall(toolCallId, toolName, args) {
      return `<div class="call">${toolName}:${JSON.stringify(args)}</div>`;
    },
    renderResult(toolCallId, toolName, result, details, isError) {
      const text = result.map((block) => block.text ?? "").join("");
      return {
        collapsed: `<div class="collapsed">${text}</div>`,
        expanded: `<div class="expanded">${text}:${JSON.stringify(details)}:${isError}</div>`,
      };
    },
  };
  const state = {
    systemPrompt: "You are a test.",
    tools: [
      {
        name: "custom_tool",
        label: "Custom",
        description: "A tool that is not template-rendered.",
        parameters: { type: "object", properties: { path: { type: "string" } } },
      },
    ],
  };
  const outputPath = join(root, "out", "custom.html");
  const written = await html.exportSessionToHtml(sm, state, { outputPath, themeName: "dark", toolRenderer: renderer });
  return { path: written, sessionText: sessionTexts.get(input) };
});

rmSync(root, { recursive: true, force: true });
process.stdout.write(JSON.stringify({ cases, themeVarCounts: themeVarOrder }, null, 1));
