// Golden values for `packages/evals/src/docker.ts`: the container arguments, task directory names and
// auth-file checks.
//
// `dockerArgs` and `taskDirectoryName` are module-private, so they are recorded the way the CLI
// reaches them: `discoverCases` and `runTask` run `docker`, replaced here by a script that records
// its argv. The fixture therefore holds the exact vectors the original builds, including the
// artifact bind mounts that carry `taskDirectoryName` and the escaped `--testNamePattern`.
//
// The uid/gid the original forwards are the machine's; those two arguments are masked.
//
// Run: node tools/suites/evals_docker.mjs crates/dpi-evals/tests/fixtures/evals_docker.json

import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const MASK_UID = "MASKED";
const MASKED_PATH = "PATH";

/// A fake `docker`: records its argv and succeeds.
const DOCKER_SCRIPT = `#!/usr/bin/env node
import { appendFileSync } from "node:fs";
appendFileSync(process.env.PI_EVAL_DOCKER_RECORD, JSON.stringify({ args: process.argv.slice(2) }) + "\\n");
process.exit(0);
`;

/// Replace the machine's uid/gid and temporary paths, so the fixture holds on any machine.
function maskArgs(args, directory) {
	return args.map((arg) => {
		const masked = arg
			.split(",")
			.map((part) =>
				part.startsWith("source=")
					? `source=${part.slice("source=".length).replaceAll(directory, MASKED_PATH)}`
					: part,
			)
			.join(",");
		if (masked.startsWith("PI_EVAL_ARTIFACT_UID=") || masked.startsWith("PI_EVAL_ARTIFACT_GID=")) {
			return `${masked.split("=")[0]}=${MASK_UID}`;
		}
		return masked;
	});
}

async function generate() {
	const docker = await import("/home/malachi/pi/packages/evals/src/docker.ts");
	const { createTaskPlan, parseDiscoveredCases } = await import("/home/malachi/pi/packages/evals/src/plan.ts");

	const directory = mkdtempSync(join(tmpdir(), "pi-evals-docker-oracle-"));
	const bin = join(directory, "bin");
	mkdirSync(bin);
	const dockerPath = join(bin, "docker");
	writeFileSync(dockerPath, DOCKER_SCRIPT);
	chmodSync(dockerPath, 0o755);
	const recordPath = join(directory, "docker.jsonl");
	writeFileSync(recordPath, "");
	process.env.PATH = `${bin}:${process.env.PATH}`;
	process.env.PI_EVAL_DOCKER_RECORD = recordPath;

	/// Run `body`, recording its value or error with the temporary directory masked.
	function attempt(body) {
		try {
			return { ok: true, value: body() };
		} catch (error) {
			return {
				ok: false,
				error: { name: error.name, message: error.message.replaceAll(directory, MASKED_PATH) },
			};
		}
	}

	const images = {
		without_docs: { name: "pi-evals-oracle-without-docs:local", id: "sha256:without" },
		with_docs: { name: "pi-evals-oracle-with-docs:local", id: "sha256:with" },
	};
	const artifactDirectory = join(directory, "artifacts");
	const authPath = join(directory, "auth.json");
	writeFileSync(authPath, "{}");
	const context = docker.createDockerContext(
		images,
		artifactDirectory,
		authPath,
		"openai-codex",
		"gpt-5.6-sol",
		3,
	);

	const fixture = {
		artifactDirectory,
		uidMasked: MASK_UID,
		images,
		context: {
			artifactDirectory,
			authPath,
			provider: "openai-codex",
			model: "gpt-5.6-sol",
			runsPerVariant: 3,
		},
	};

	// `discoverCases` for both variants: the entry point, the files and the forwarded vitest filters.
	fixture.discovery = ["without_docs", "with_docs"].map((variant) => ({
		variant,
		files: ["evals/models.docs.eval.ts"],
		vitestArgs: ["-t", "Add model"],
		output: attempt(() =>
			docker.discoverCases(context, variant, ["evals/models.docs.eval.ts"], ["-t", "Add model"]).replaceAll(directory, MASKED_PATH),
		),
	}));

	// `runTask` for two tasks: its output directory is `tasks/<taskDirectoryName>`, and the test-name
	// pattern is the escaped `"<eval set> <case>"`.
	const tasks = createTaskPlan(
		parseDiscoveredCases([
			{ name: "Add model > adds the model", file: "evals/models.docs.eval.ts" },
			{ name: "Add model > removes the model (v2)", file: "evals/models.docs.eval.ts" },
		]),
		"openai-codex/gpt-5.6-sol",
		2,
	);
	fixture.tasks = tasks.map((task) => ({
		task,
		output: attempt(() =>
			String(docker.runTask(context, task) ?? "absent").replaceAll(directory, MASKED_PATH),
		),
	}));

	// `requireEvalAuthFile`: a missing file, a directory, invalid JSON, a missing provider entry.
	const agentDirs = {
		missing: join(directory, "missing-agent"),
		directory: join(directory, "dir-agent"),
		invalid: join(directory, "invalid-agent"),
		other_provider: join(directory, "other-agent"),
		valid: join(directory, "valid-agent"),
	};
	for (const path of Object.values(agentDirs)) mkdirSync(path, { recursive: true });
	writeFileSync(join(agentDirs.invalid, "auth.json"), "{not json");
	writeFileSync(join(agentDirs.other_provider, "auth.json"), JSON.stringify({ anthropic: {} }));
	writeFileSync(join(agentDirs.valid, "auth.json"), JSON.stringify({ "openai-codex": { type: "api_key" } }));
	mkdirSync(join(agentDirs.directory, "auth.json"));

	const previousAgentDir = process.env.PI_CODING_AGENT_DIR;
	fixture.auth = Object.entries(agentDirs).map(([name, agentDir]) => {
		process.env.PI_CODING_AGENT_DIR = agentDir;
		return {
			name,
			result: attempt(() => {
				const path = docker.requireEvalAuthFile("openai-codex");
				return path === join(agentDir, "auth.json")
					? "found"
					: path.replaceAll(directory, MASKED_PATH);
			}),
		};
	});
	if (previousAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
	else process.env.PI_CODING_AGENT_DIR = previousAgentDir;

	// Every argv the two entry points built, in order.
	fixture.dockerInvocations = readFileSync(recordPath, "utf8")
		.split("\n")
		.filter((line) => line !== "")
		.map((line) => maskArgs(JSON.parse(line).args, directory));

	rmSync(directory, { recursive: true, force: true });
	return fixture;
}

async function main() {
	const { writeFileSync } = await import("node:fs");
	const result = await generate();
	writeFileSync(process.argv[2] ?? "/dev/stdout", `${JSON.stringify(result, null, "\t")}\n`);
	console.error(`evals_docker: ${JSON.stringify(result).length} bytes`);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) await main();

export { generate };
