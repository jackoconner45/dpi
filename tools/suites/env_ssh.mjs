// Golden values for `packages/env/src/ssh.ts`: argument construction, platform detection and the
// host-key scan.
//
// `ssh` is replaced by a script earlier in `PATH`, so the original's own argument vectors are
// recorded: exactly what it passes for a platform probe and a host-key scan. The fake `ssh` records
// every invocation, which is what the fixture's `ssh_invocations` holds; `ssh-keygen` is the real
// one, so the fingerprints are those of the fixed key the scan writes.
//
// Run: node tools/suites/env_ssh.mjs crates/dpi-env/tests/fixtures/env_ssh.json

import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

/// A POSIX probe answer, as `detectPlatform` parses it.
const POSIX_PROBE_LINUX = "PI-ENV-PROBE\nLinux\nx86_64\nGNU/Linux\n/home/oracle\n/tmp\n-";
const POSIX_PROBE_ANDROID = [
	"PI-ENV-PROBE",
	"Linux",
	"aarch64",
	"Android",
	"/data/data/com.termux/files/home",
	"/data/data/com.termux/files/usr/tmp",
	"/data/data/com.termux/files/usr/lib/libtermux-exec.so",
].join("\n");
const POSIX_PROBE_DARWIN = "banner line\nPI-ENV-PROBE\nDarwin\narm64\nDarwin\n/Users/oracle\n/var/folders\n-";
const POSIX_PROBE_MINGW = "PI-ENV-PROBE\nMINGW64_NT-10.0\nx86_64\nMsys\n-\n-\n-";
const WINDOWS_PROBE = "PI-ENV-PROBE\nWindows\nX64\n-\nC:\\Users\\oracle\n-\n-";

/// A fake `ssh`: it records its argv and answers from `PI_ENV_SSH_SCRIPT` by remote command.
///
/// A production command line is also kept here verbatim, because `UserKnownHostsFile="..."` is
/// where `scanHostKey` expects the key the host presented.
const SSH_SCRIPT = `#!/usr/bin/env node
import { appendFileSync, writeFileSync } from "node:fs";

const args = process.argv.slice(2);
const command = args[args.length - 1];
const script = JSON.parse(process.env.PI_ENV_SSH_SCRIPT ?? "{}");
if (process.env.PI_ENV_SSH_RECORD) {
	appendFileSync(process.env.PI_ENV_SSH_RECORD, JSON.stringify({ args }) + "\\n");
}
// A key ending in a star matches by prefix, for the PowerShell command that carries encoded script;
// the longest prefix wins, so the bare default does not swallow a more specific command.
const prefixes = Object.keys(script)
	.filter((key) => key.endsWith("*") && key !== "*" && command.startsWith(key.slice(0, -1)))
	.sort((a, b) => b.length - a.length);
const answer = script[command] ?? (prefixes[0] ? script[prefixes[0]] : script["*"]) ?? { stdout: "", status: 0 };
if (answer.knownHosts) {
	const option = args.find((arg) => arg.startsWith("UserKnownHostsFile="));
	const file = option.slice("UserKnownHostsFile=".length).replaceAll('"', "").replaceAll("%%", "%");
	writeFileSync(file, answer.knownHosts);
}
if (answer.stderr) process.stderr.write(answer.stderr);
if (answer.stdout) process.stdout.write(answer.stdout);
process.exit(answer.status ?? 0);
`;

/// A real `ssh-ed25519` host key: `scanHostKey` reads the file with the real `ssh-keygen -lf`, so the
/// fingerprints in the fixture are the ones this key produces.
const HOST_KEY_LINE =
	"laptop ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";

function writeExecutable(path, text) {
	writeFileSync(path, text);
	chmodSync(path, 0o755);
}

const BASE_TARGET = { host: "laptop", knownHostsFile: "/home/oracle/.pi/known_hosts", hostKeyAlias: "pi-env-laptop" };

const ARGUMENT_CASES = [
	{ name: "bare", target: { ...BASE_TARGET } },
	{
		name: "user_port_identity_config",
		target: { ...BASE_TARGET, user: "bob", port: 2222, identityFile: "/keys/id", configFile: "/cfg" },
	},
	{ name: "percent_in_known_hosts", target: { ...BASE_TARGET, knownHostsFile: "/tmp/a%b" } },
	{ name: "ssh_program_and_port_22", target: { ...BASE_TARGET, ssh: "/custom/ssh", port: 22 } },
];

const REFUSAL_CASES = [
	["empty host", { knownHostsFile: "/k", hostKeyAlias: "a", host: "" }],
	["option as host", { knownHostsFile: "/k", hostKeyAlias: "a", host: "-oProxyCommand=x" }],
	["space in host", { knownHostsFile: "/k", hostKeyAlias: "a", host: "a b" }],
	["empty alias", { knownHostsFile: "/k", hostKeyAlias: "", host: "h" }],
	["space in user", { knownHostsFile: "/k", hostKeyAlias: "a", host: "h", user: "a b" }],
	["port zero", { knownHostsFile: "/k", hostKeyAlias: "a", host: "h", port: 0 }],
	["port too large", { knownHostsFile: "/k", hostKeyAlias: "a", host: "h", port: 65536 }],
	["fractional port", { knownHostsFile: "/k", hostKeyAlias: "a", host: "h", port: 22.5 }],
	["quote in known hosts", { knownHostsFile: '/k"j', hostKeyAlias: "a", host: "h" }],
	["empty known hosts", { knownHostsFile: "", hostKeyAlias: "a", host: "h" }],
];

async function generate() {
	const { sshArguments, detectPlatform, scanHostKey, packagedDaemon, localDaemon } = await import(
		"/home/malachi/pi/packages/env/src/ssh.ts"
	);
	const directory = mkdtempSync(join(tmpdir(), "pi-env-ssh-oracle-"));
	const bin = join(directory, "bin");
	mkdirSync(bin);
	writeExecutable(join(bin, "ssh"), SSH_SCRIPT);
	const recordPath = join(directory, "ssh-record.jsonl");
	process.env.PATH = `${bin}:${process.env.PATH}`;
	process.env.PI_ENV_SSH_RECORD = recordPath;
	process.env.PI_ENV_SSH_SCRIPT = "{}";

	const fixture = {};

	fixture.arguments = ARGUMENT_CASES.map(({ name, target }) => ({
		name,
		args: sshArguments(target),
	}));
	fixture.accept_new = sshArguments(BASE_TARGET, false);
	fixture.scan_known_hosts_file = sshArguments(BASE_TARGET, false, "/tmp/scanned");

	fixture.refusals = REFUSAL_CASES.map(([name, target]) => {
		try {
			return { name, args: sshArguments(target) };
		} catch (error) {
			return { name, error: error.message };
		}
	});

	fixture.packaged_daemon = {
		linux_x64: packagedDaemon({ platform: "linux", arch: "x64" }),
		windows_arm64: packagedDaemon({ platform: "windows", arch: "arm64" }),
	};
	fixture.local_daemon_suffix = localDaemon().split("/bin/").at(-1);

	/// Run `detectPlatform` with the fake `ssh` answering `answers` by remote command.
	async function detect(name, answers) {
		process.env.PI_ENV_SSH_SCRIPT = JSON.stringify(answers);
		try {
			fixture[name] = { remote: await detectPlatform({ ...BASE_TARGET, host: "laptop" }) };
		} catch (error) {
			fixture[name] = { error: error.message };
		}
	}

	await detect("detect_linux", { "*": { stdout: POSIX_PROBE_LINUX } });
	await detect("detect_darwin_with_banner", { "*": { stdout: POSIX_PROBE_DARWIN } });
	await detect("detect_android_termux", { "*": { stdout: POSIX_PROBE_ANDROID } });
	// A Windows host answers the POSIX probe with an error, then the PowerShell probe; `echo %OS%`
	// says whether the default shell is cmd.exe or PowerShell.
	await detect("detect_windows_cmd", {
		"powershell *": { stdout: WINDOWS_PROBE },
		"*": { stderr: "sh: not found\n", status: 127 },
		"echo %OS%": { stdout: "Windows_NT\r\n" },
	});
	await detect("detect_windows_powershell", {
		"powershell *": { stdout: WINDOWS_PROBE },
		"*": { stderr: "sh: not found\n", status: 127 },
		"echo %OS%": { stdout: "%OS%\r\n" },
	});
	// Git Bash as the ssh shell: a MINGW answer is followed by the PowerShell probe.
	await detect("detect_mingw", {
		"powershell *": { stdout: WINDOWS_PROBE },
		"*": { stdout: POSIX_PROBE_MINGW },
	});
	await detect("detect_unsupported_arch", {
		"*": { stdout: "PI-ENV-PROBE\nLinux\nriscv64\nGNU/Linux\n/home/oracle\n/tmp\n-" },
	});
	await detect("detect_unsupported_system", {
		"*": { stdout: "PI-ENV-PROBE\nFreeBSD\nx86_64\nFreeBSD\n/home/oracle\n/tmp\n-" },
	});
	await detect("detect_no_probe_line", { "*": { stdout: "just a banner\n" } });

	// `scanHostKey`: connect with `accept-new` against a temporary file, then read the key back.
	process.env.PI_ENV_SSH_SCRIPT = JSON.stringify({
		"exit 0": { knownHosts: `${HOST_KEY_LINE}\n` },
	});
	try {
		const scanned = await scanHostKey({ ...BASE_TARGET, host: "laptop" });
		fixture.scan_host_key = { lines: scanned.lines, fingerprints: scanned.fingerprints };
	} catch (error) {
		fixture.scan_host_key = { error: error.message };
	}
	// A host that presents no key at all.
	process.env.PI_ENV_SSH_SCRIPT = JSON.stringify({ "exit 0": { stdout: "" } });
	try {
		await scanHostKey({ ...BASE_TARGET, host: "laptop" });
		fixture.scan_host_key_missing = { error: null };
	} catch (error) {
		fixture.scan_host_key_missing = { error: error.message };
	}

	// Every `ssh` invocation the scenarios made, with the temporary scan path normalized.
	const invocations = readFileSync(recordPath, "utf8")
		.split("\n")
		.filter((line) => line !== "")
		.map((line) => JSON.parse(line));
	fixture.ssh_invocations = invocations.map(({ args }) => ({
		args: args.map((arg) =>
			arg
				.replaceAll(/pi-env-hostkey-[^/"\\]+/g, "pi-env-hostkey-TMP")
				.replaceAll(/pi-env-hostkey-TMP/g, "pi-env-hostkey-TMP"),
		),
	}));

	rmSync(directory, { recursive: true, force: true });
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
	const output = process.argv[2] ?? "/dev/stdout";
	const result = await generate();
	writeFileSync(output, `${JSON.stringify(result, null, "\t")}\n`);
	console.error(`env_ssh: ${JSON.stringify(result).length} bytes`);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) await main();

export { generate };
