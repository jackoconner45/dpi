// Golden values for `packages/evals/src/cli.ts`: the real CLI, run as a child process.
//
// `parseEvalCli` and the helpers around it are module-private and `cli.ts` runs its `main` on import,
// so the only way to record them is to run the CLI. Two kinds of run are recorded:
//
//   * refusals: each argument set runs until the parser, the file selection or the auth file refuses
//     it; the fixture holds the message and the exit code.
//   * one end-to-end run with a fake `docker` on `PATH`: it answers `build` and `image inspect`,
//     writes `discovered-tests.json` for a discovery run and `vitest.json` for a task, so the CLI
//     reaches its artifacts. The fixture holds the docker argv the CLI built (which reveals the
//     parsed provider, model and repetition count), `protocol.json` and its digest,
//     `expected-runs.json`, `observations.jsonl`, `report.json`, `report.txt` and the exit code.
//
// Run: node tools/suites/evals_cli.mjs crates/dpi-evals/tests/fixtures/evals_cli.json

import { spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const CLI = "/home/malachi/pi/packages/evals/src/cli.ts";
const PACKAGE_ROOT = "/home/malachi/pi/packages/evals";
const ARTIFACT_ROOT = join(PACKAGE_ROOT, ".eval");

const DISCOVERED = JSON.stringify([
	{ name: "Add model > adds the model", file: "/repo/packages/evals/evals/models.docs.eval.ts" },
	{ name: "Add model > removes the model", file: "/repo/packages/evals/evals/models.docs.eval.ts" },
]);

/// A fake `docker`: it records its argv, reports an image id, and writes what the CLI then reads.
const DOCKER_SCRIPT = `#!/usr/bin/env node
import { appendFileSync, mkdirSync, writeFileSync } from "node:fs";

const args = process.argv.slice(2);
appendFileSync(process.env.PI_EVAL_DOCKER_RECORD, JSON.stringify({ args }) + "\\n");
if (args[0] === "build") process.exit(0);
if (args[0] === "image") {
	process.stdout.write("sha256:" + args[args.length - 1].replaceAll(/[^a-z]/g, "") + "\\n");
	process.exit(0);
}
if (args[0] === "run") {
	const mount = args.find((arg) => arg.startsWith("type=bind,source=") && arg.endsWith("target=/artifacts"));
	const directory = mount.slice("type=bind,source=".length, -",target=/artifacts".length);
	mkdirSync(directory, { recursive: true });
	if (args.includes("--discover")) {
		writeFileSync(directory + "/discovered-tests.json", ${JSON.stringify(DISCOVERED)});
	} else {
		writeFileSync(directory + "/vitest.json", JSON.stringify({ testResults: [] }));
	}
	process.exit(0);
}
process.exit(0);
`;

async function generate() {
	const directory = mkdtempSync(join(tmpdir(), "pi-evals-cli-oracle-"));
	const bin = join(directory, "bin");
	mkdirSync(bin);
	const dockerPath = join(bin, "docker");
	writeFileSync(dockerPath, DOCKER_SCRIPT);
	chmodSync(dockerPath, 0o755);
	const dockerRecord = join(directory, "docker.jsonl");
	writeFileSync(dockerRecord, "");

	const emptyAgentDir = join(directory, "empty-agent");
	mkdirSync(emptyAgentDir);
	const authedAgentDir = join(directory, "authed-agent");
	mkdirSync(authedAgentDir);
	writeFileSync(
		join(authedAgentDir, "auth.json"),
		JSON.stringify({ "openai-codex": { type: "oauth", access: "oracle", refresh: "oracle", expires: 0 } }),
	);

	const hadArtifacts = existsSync(ARTIFACT_ROOT);

	function runCli(args, environment, { docker = false } = {}) {
		const result = spawnSync(process.execPath, [CLI, ...args], {
			encoding: "utf8",
			env: {
				PATH: docker ? `${bin}:${process.env.PATH}` : process.env.PATH,
				HOME: process.env.HOME,
				// `report.txt` holds the styled text a run prints to a terminal.
				FORCE_COLOR: "3",
				PI_EVAL_DOCKER_RECORD: dockerRecord,
				...environment,
			},
		});
		// The CLI reports through Node's uncaught-error printer: the one `Error: ...` line is its
		// message, and the frames below it are the printer's.
		const clean = (result.stderr ?? "").replaceAll(/\u001b\[[0-9;]*m/g, "");
		const message = clean
			.split("\n")
			.map((line) => line.trim())
			.find((line) => line.startsWith("Error: "));
		return {
			exitCode: result.status,
			error: message === undefined ? null : message.slice("Error: ".length).replaceAll(directory, "TMP"),
			stdout: result.stdout ?? "",
		};
	}

	const fixture = {};

	// Refusals and the stages a valid parse reaches without an auth file.
	const parseCases = [
		{ name: "missing_model", args: [], environment: { PI_CODING_AGENT_DIR: emptyAgentDir } },
		{ name: "only_provider", args: [], environment: { PI_CODING_AGENT_DIR: emptyAgentDir, PI_PROVIDER: "p" } },
		{ name: "only_model", args: [], environment: { PI_CODING_AGENT_DIR: emptyAgentDir, PI_MODEL: "m" } },
		{ name: "blank_env", args: [], environment: { PI_CODING_AGENT_DIR: emptyAgentDir, PI_PROVIDER: " ", PI_MODEL: " " } },
		{ name: "missing_option_value", args: ["--provider"], environment: { PI_CODING_AGENT_DIR: emptyAgentDir } },
		{ name: "option_value_is_option", args: ["--provider", "--model", "m"], environment: { PI_CODING_AGENT_DIR: emptyAgentDir } },
		{ name: "empty_inline_value", args: ["--model="], environment: { PI_CODING_AGENT_DIR: emptyAgentDir } },
		{ name: "unsupported_argument", args: ["--unknown"], environment: { PI_CODING_AGENT_DIR: emptyAgentDir } },
		{ name: "missing_filter_value", args: ["-t"], environment: { PI_CODING_AGENT_DIR: emptyAgentDir } },
		{ name: "empty_test_name_pattern", args: ["--testNamePattern="], environment: { PI_CODING_AGENT_DIR: emptyAgentDir } },
		{
			name: "zero_runs",
			args: ["--provider", "p", "--model", "m", "--runs-per-variant", "0"],
			environment: { PI_CODING_AGENT_DIR: emptyAgentDir },
		},
		{
			name: "fractional_runs",
			args: ["--provider", "p", "--model", "m", "--runs-per-variant", "1.5"],
			environment: { PI_CODING_AGENT_DIR: emptyAgentDir },
		},
		{
			name: "non_doc_selection",
			args: ["--provider", "p", "--model", "m", "evals/smoke.eval.ts"],
			environment: { PI_CODING_AGENT_DIR: emptyAgentDir },
		},
		{
			name: "outside_package",
			args: ["--provider", "p", "--model", "m", "../tui/src/index.ts"],
			environment: { PI_CODING_AGENT_DIR: emptyAgentDir },
		},
		// A valid parse with no auth file: the message names the file `requireEvalAuthFile` looked for.
		{
			name: "no_auth_file",
			args: ["--provider", "openai-codex", "--model", "gpt-5.6-sol", "evals/models.docs.eval.ts"],
			environment: { PI_CODING_AGENT_DIR: emptyAgentDir },
		},
	];
	fixture.parse = parseCases.map(({ name, args, environment }) => ({
		name,
		args,
		environment: {
			provider: environment.PI_PROVIDER ?? null,
			model: environment.PI_MODEL ?? null,
			runsPerVariant: null,
			agentDir: environment.PI_CODING_AGENT_DIR === authedAgentDir ? "authed" : "empty",
		},
		result: (({ error, exitCode }) => ({ exitCode, error }))(runCli(args, environment)),
	}));

	// End-to-end: the model selection comes from the environment, the repetition count from the
	// environment too, so the docker argv shows what the parser made of both.
	const runResult = runCli(
		["evals/models.docs.eval.ts"],
		{
			PI_CODING_AGENT_DIR: authedAgentDir,
			PI_PROVIDER: " openai-codex ",
			PI_MODEL: " gpt-5.6-sol ",
			PI_EVAL_RUNS_PER_VARIANT: " 2 ",
		},
		{ docker: true },
	);

	const runIds = existsSync(ARTIFACT_ROOT) ? readFileSync("/dev/null", "utf8") || [] : [];
	void runIds;
	// The CLI creates one artifact directory per run; take the newest one.
	let artifactDirectory = null;
	if (existsSync(ARTIFACT_ROOT)) {
		const { readdirSync } = await import("node:fs");
		const entries = readdirSync(ARTIFACT_ROOT)
			.filter((entry) => entry !== "")
			.sort();
		artifactDirectory = entries.length > 0 ? join(ARTIFACT_ROOT, entries[entries.length - 1]) : null;
	}
	const read = (name) =>
		artifactDirectory === null ? null : JSON.parse(readFileSync(join(artifactDirectory, name), "utf8"));
	const readText = (name) =>
		artifactDirectory === null ? null : readFileSync(join(artifactDirectory, name), "utf8");

	fixture.end_to_end = {
		args: ["evals/models.docs.eval.ts"],
		environment: {
			provider: " openai-codex ",
			model: " gpt-5.6-sol ",
			runsPerVariant: " 2 ",
			agentDir: "authed",
		},
		exitCode: runResult.exitCode,
		error: runResult.error,
		dockerInvocations: readFileSync(dockerRecord, "utf8")
			.split("\n")
			.filter((line) => line !== "")
			.map((line) => JSON.parse(line).args)
			.map((args) =>
				args.map((arg) =>
					arg
						.replaceAll(/type=bind,source=[^,]*\/\.eval\/[^,]*/g, "type=bind,source=ARTIFACTS")
						.replaceAll(/type=bind,source=[^,]*pi-evals-cli-oracle-[^,]*/g, "type=bind,source=TMP"),
				),
			),
		protocol: read("protocol.json"),
		protocolText: readText("protocol.json"),
		expectedRuns: read("expected-runs.json"),
		observations: readText("observations.jsonl"),
		report: read("report.json"),
		reportText: readText("report.txt"),
	};

	// The artifact directory the CLI created is a run artifact, not a fixture.
	if (!hadArtifacts) {
		rmSync(ARTIFACT_ROOT, { recursive: true, force: true });
	} else if (artifactDirectory !== null) {
		rmSync(artifactDirectory, { recursive: true, force: true });
	}
	rmSync(directory, { recursive: true, force: true });
	void PACKAGE_ROOT;
	return fixture;
}

async function main() {
	if (!process.execArgv.some((argument) => argument.includes("source"))) {
		const { spawnSync } = await import("node:child_process");
		const result = spawnSync(
			process.execPath,
			["--conditions=source", ...process.execArgv, process.argv[1], ...process.argv.slice(2)],
			{ stdio: "inherit" },
		);
		process.exit(result.status ?? 1);
	}
	const { writeFileSync } = await import("node:fs");
	const result = await generate();
	writeFileSync(process.argv[2] ?? "/dev/stdout", `${JSON.stringify(result, null, "\t")}\n`);
	console.error(`evals_cli: ${JSON.stringify(result).length} bytes`);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) await main();

export { generate };
