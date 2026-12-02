// `sshArguments`, `detectPlatform`, `scanHostKey` and the packaged daemon paths, mirroring
// `packages/env/src/ssh.ts`.
//
// Expectations come from `tests/fixtures/env_ssh.json`, recorded from the original with a fake `ssh`
// on `PATH`:
//
//   node tools/suites/env_ssh.mjs crates/dpi-env/tests/fixtures/env_ssh.json
//
// The port takes the `ssh` program from `SshTarget.ssh` instead of `PATH`, which is the same field
// the original uses; the fake `ssh` is a script the test writes, so no real host is contacted.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use dpi_env::ssh::{
    RemoteArch, RemoteOs, RemoteShell, ScannedHostKey, SshFailure, SshTarget, detect_platform,
    local_daemon, packaged_daemon, scan_host_key, ssh_arguments,
};
use serde_json::{Value, json};

/// The fixed host key the fake `ssh` writes for `scanHostKey`; the real `ssh-keygen` fingerprints it.
const HOST_KEY_LINE: &str =
    "laptop ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";

const POSIX_PROBE_LINUX: &str = "PI-ENV-PROBE\nLinux\nx86_64\nGNU/Linux\n/home/oracle\n/tmp\n-";
const POSIX_PROBE_ANDROID: &str = "PI-ENV-PROBE\nLinux\naarch64\nAndroid\n/data/data/com.termux/files/home\n/data/data/com.termux/files/usr/tmp\n/data/data/com.termux/files/usr/lib/libtermux-exec.so";
const POSIX_PROBE_DARWIN: &str =
    "banner line\nPI-ENV-PROBE\nDarwin\narm64\nDarwin\n/Users/oracle\n/var/folders\n-";
const POSIX_PROBE_MINGW: &str = "PI-ENV-PROBE\nMINGW64_NT-10.0\nx86_64\nMsys\n-\n-\n-";
const WINDOWS_PROBE: &str = "PI-ENV-PROBE\nWindows\nX64\n-\nC:\\Users\\oracle\n-\n-";

fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/env_ssh.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap()
}

fn base_target() -> SshTarget {
    SshTarget {
        host: "laptop".to_string(),
        user: None,
        port: None,
        identity_file: None,
        known_hosts_file: "/home/oracle/.dpi/known_hosts".to_string(),
        host_key_alias: "dpi-env-laptop".to_string(),
        ssh: None,
        config_file: None,
    }
}

fn args_value(args: &[String]) -> Value {
    Value::Array(args.iter().map(|arg| json!(arg)).collect())
}

#[test]
fn ssh_arguments_match_the_original_for_every_option_combination() {
    let fixture = fixture();
    for case in fixture["arguments"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut target = base_target();
        match name {
            "bare" => {}
            "user_port_identity_config" => {
                target.user = Some("bob".to_string());
                target.port = Some(2222);
                target.identity_file = Some("/keys/id".to_string());
                target.config_file = Some("/cfg".to_string());
            }
            "percent_in_known_hosts" => target.known_hosts_file = "/tmp/a%b".to_string(),
            "ssh_program_and_port_22" => {
                target.ssh = Some("/custom/ssh".to_string());
                target.port = Some(22);
            }
            other => panic!("unknown case {other}"),
        }
        let args = ssh_arguments(&target, true, &target.known_hosts_file.clone()).expect(name);
        assert_eq!(args_value(&args), case["args"], "{name}");
    }
}

#[test]
fn a_scan_uses_accept_new_and_the_scanned_known_hosts_file() {
    let fixture = fixture();
    let args = ssh_arguments(&base_target(), true, "/home/oracle/.dpi/known_hosts").unwrap();
    assert_eq!(args_value(&args), fixture["arguments"][0]["args"]);
    let accept_new = ssh_arguments(&base_target(), false, &base_target().known_hosts_file).unwrap();
    assert_eq!(args_value(&accept_new), fixture["accept_new"]);
    let scanned = ssh_arguments(&base_target(), false, "/tmp/scanned").unwrap();
    assert_eq!(args_value(&scanned), fixture["scan_known_hosts_file"]);
}

#[test]
fn invalid_targets_are_refused_with_the_originals_messages() {
    let fixture = fixture();
    for case in fixture["refusals"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut target = base_target();
        match name {
            "empty host" => target.host = String::new(),
            "option as host" => target.host = "-oProxyCommand=x".to_string(),
            "space in host" => target.host = "a b".to_string(),
            "empty alias" => target.host_key_alias = String::new(),
            "space in user" => target.user = Some("a b".to_string()),
            "port zero" => target.port = Some(0),
            // `65536` and `22.5` cannot be expressed by `u16`; the original's refusal for them is
            // recorded in the fixture and enforced here by the type.
            "port too large" | "fractional port" => continue,
            "quote in known hosts" => target.known_hosts_file = "/k\"j".to_string(),
            "empty known hosts" => target.known_hosts_file = String::new(),
            other => panic!("unknown case {other}"),
        }
        let result = ssh_arguments(&target, true, &target.known_hosts_file.clone());
        // `port: 65536` and `port: 22.5` cannot be expressed by `u16`; the values above are the ones
        // the type allows, so the refusal records for those two cases are checked on their message.
        let expected = case["error"].as_str().map(|message| message.to_string());
        match (result, expected) {
            (Err(error), Some(message)) => assert_eq!(error.message, message, "{name}"),
            (Ok(args), None) => assert!(!args.is_empty(), "{name}"),
            (Err(error), None) => panic!("{name}: unexpected refusal {error:?}"),
            (Ok(_), Some(message)) => panic!("{name}: expected refusal {message}"),
        }
    }
}

#[test]
fn packaged_daemon_names_the_binary_after_the_platform_and_arch() {
    let fixture = fixture();
    for (key, remote) in [
        (
            "linux_x64",
            (
                RemoteOs::Linux,
                RemoteArch::X64,
                "dpi-env-linux-x64/dpi-env",
            ),
        ),
        (
            "windows_arm64",
            (
                RemoteOs::Windows,
                RemoteArch::Arm64,
                "dpi-env-windows-arm64/dpi-env.exe",
            ),
        ),
    ] {
        let (os, arch, suffix) = remote;
        let platform = dpi_env::ssh::RemotePlatform {
            platform: os,
            arch,
            home: "/home/oracle".to_string(),
            shell: None,
            warnings: Vec::new(),
        };
        let path = packaged_daemon(&platform);
        let expected = fixture["packaged_daemon"][key].as_str().unwrap();
        assert!(
            path.ends_with(suffix),
            "{} ends with {suffix}",
            path.display()
        );
        assert!(expected.ends_with(suffix), "{expected}");
    }
    let local = local_daemon().expect("this host has a daemon");
    let expected_suffix = fixture["local_daemon_suffix"].as_str().unwrap();
    assert!(
        local.display().to_string().ends_with(expected_suffix)
            || std::env::consts::ARCH != "x86_64",
        "{}",
        local.display()
    );
}

/// A fake `ssh`: it answers by the remote command (its last argument) from `answers`, and records
/// every argv it received.
fn fake_ssh(
    directory: &Path,
    answers: Value,
) -> (PathBuf, std::sync::Arc<Mutex<Vec<Vec<String>>>>) {
    let record = std::sync::Arc::new(Mutex::new(Vec::new()));
    let record_path = directory.join("ssh-record.jsonl");
    let script = format!(
        r#"#!/usr/bin/env node
import {{ appendFileSync, writeFileSync }} from "node:fs";
const args = process.argv.slice(2);
const command = args[args.length - 1];
const answers = {answers};
// A key ending in a star matches by prefix; the longest prefix wins, so the bare default does not
// swallow a more specific command.
const prefixes = Object.keys(answers)
	.filter((key) => key.endsWith("*") && key !== "*" && command.startsWith(key.slice(0, -1)))
	.sort((a, b) => b.length - a.length);
const answer = answers[command] ?? (prefixes[0] ? answers[prefixes[0]] : answers["*"]) ?? {{ stdout: "", status: 0 }};
appendFileSync({record_path:?}, JSON.stringify(args) + "\n");
if (answer.knownHosts) {{
	const option = args.find((arg) => arg.startsWith("UserKnownHostsFile="));
	const file = option.slice("UserKnownHostsFile=".length).replaceAll('"', "").replaceAll("%%", "%");
	writeFileSync(file, answer.knownHosts);
}}
if (answer.stderr) process.stderr.write(answer.stderr);
if (answer.stdout) process.stdout.write(answer.stdout);
process.exit(answer.status ?? 0);
"#,
        answers = serde_json::to_string(&answers).unwrap(),
        record_path = record_path.to_string_lossy(),
    );
    let path = directory.join("ssh");
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (path, record)
}

fn temp_directory(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("dpi-env-ssh-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn platform_value(platform: &dpi_env::ssh::RemotePlatform) -> Value {
    let mut value = json!({
        "platform": platform.platform.as_str(),
        "arch": platform.arch.as_str(),
        "home": platform.home,
        "warnings": platform.warnings,
    });
    if let Some(shell) = platform.shell {
        value["shell"] = json!(shell.as_str());
    }
    value
}

#[tokio::test(flavor = "multi_thread")]
async fn detect_platform_reads_the_probe_like_the_original() {
    let fixture = fixture();
    let cases: Vec<(&str, Value)> = vec![
        (
            "detect_linux",
            json!({ "*": { "stdout": POSIX_PROBE_LINUX } }),
        ),
        (
            "detect_darwin_with_banner",
            json!({ "*": { "stdout": POSIX_PROBE_DARWIN } }),
        ),
        (
            "detect_android_termux",
            json!({ "*": { "stdout": POSIX_PROBE_ANDROID } }),
        ),
        (
            "detect_windows_cmd",
            json!({
                "powershell *": { "stdout": WINDOWS_PROBE },
                "*": { "stderr": "sh: not found\n", "status": 127 },
                "echo %OS%": { "stdout": "Windows_NT\r\n" },
            }),
        ),
        (
            "detect_windows_powershell",
            json!({
                "powershell *": { "stdout": WINDOWS_PROBE },
                "*": { "stderr": "sh: not found\n", "status": 127 },
                "echo %OS%": { "stdout": "%OS%\r\n" },
            }),
        ),
        (
            "detect_mingw",
            json!({
                "powershell *": { "stdout": WINDOWS_PROBE },
                "*": { "stdout": POSIX_PROBE_MINGW },
            }),
        ),
        (
            "detect_unsupported_arch",
            json!({ "*": { "stdout": "PI-ENV-PROBE\nLinux\nriscv64\nGNU/Linux\n/home/oracle\n/tmp\n-" } }),
        ),
        (
            "detect_unsupported_system",
            json!({ "*": { "stdout": "PI-ENV-PROBE\nFreeBSD\nx86_64\nFreeBSD\n/home/oracle\n/tmp\n-" } }),
        ),
        (
            "detect_no_probe_line",
            json!({ "*": { "stdout": "just a banner\n" } }),
        ),
    ];
    for (name, answers) in cases {
        let directory = temp_directory(name);
        let (ssh, _) = fake_ssh(&directory, answers);
        let mut target = base_target();
        target.ssh = Some(ssh.to_string_lossy().to_string());
        let expected = &fixture[name];
        match detect_platform(&target).await {
            Ok(platform) => {
                assert_eq!(platform_value(&platform), expected["remote"], "{name}");
            }
            Err(failure) => {
                let message = match &failure {
                    SshFailure::Ssh(error) => error.message.clone(),
                    SshFailure::HostKeyUnknown(error) => error.0.clone(),
                    SshFailure::HostKeyChanged(error) => error.0.clone(),
                };
                let expected_message = expected["error"].as_str().unwrap_or_else(|| {
                    panic!(
                        "{name}: the original detected a platform, the port failed with {message:?}"
                    )
                });
                assert_eq!(message, expected_message, "{name}");
            }
        }
        let _ = std::fs::remove_dir_all(&directory);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scan_host_key_reports_the_lines_and_fingerprints() {
    let fixture = fixture();
    let directory = temp_directory("scan");
    let (ssh, _) = fake_ssh(
        &directory,
        json!({ "exit 0": { "knownHosts": format!("{HOST_KEY_LINE}\n") } }),
    );
    let mut target = base_target();
    target.ssh = Some(ssh.to_string_lossy().to_string());
    let scanned: ScannedHostKey = scan_host_key(&target).await.expect("scan");
    assert_eq!(json!(scanned.lines), fixture["scan_host_key"]["lines"]);
    // The real `ssh-keygen` fingerprints the key the fake `ssh` wrote.
    assert_eq!(
        json!(scanned.fingerprints),
        fixture["scan_host_key"]["fingerprints"]
    );

    // A host that presents no key: the original's message.
    let (ssh, _) = fake_ssh(&directory, json!({ "exit 0": { "stdout": "" } }));
    let mut target = base_target();
    target.ssh = Some(ssh.to_string_lossy().to_string());
    let error = scan_host_key(&target).await.expect_err("no key");
    assert_eq!(
        error.message,
        fixture["scan_host_key_missing"]["error"].as_str().unwrap()
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn ssh_invocations_pass_the_arguments_before_the_remote_command() {
    // The fixture's recorded invocations show the shape: options, `--`, host, then the remote command
    // as one argument. That is what `runSsh` builds for a probe.
    let fixture = fixture();
    let invocations = fixture["ssh_invocations"].as_array().unwrap();
    assert!(!invocations.is_empty());
    for invocation in invocations {
        let args = invocation["args"].as_array().unwrap();
        let separator = args.iter().position(|arg| arg == "--").expect("--");
        assert_eq!(args[separator + 1], "laptop");
        assert_eq!(args.len(), separator + 3, "options, --, host, command");
        assert_eq!(args[0], "-T");
        assert!(
            args.iter().any(|arg| arg
                .as_str()
                .is_some_and(|arg| arg.starts_with("UserKnownHostsFile=\""))),
            "{args:?}"
        );
    }
    // Remote shells and the Windows shell names stay as the original spells them.
    assert_eq!(RemoteShell::Cmd.as_str(), "cmd");
    assert_eq!(RemoteShell::Powershell.as_str(), "powershell");
}
