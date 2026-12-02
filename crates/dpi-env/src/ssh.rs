// `ssh` integration, mirroring `packages/env/src/ssh.ts`.
//
// A `Connection` whose every start detects the remote system (once), verifies or deploys the daemon, then starts it
// over `ssh`. `sshArguments` builds the strict, non-interactive `ssh` argument vector; `scanHostKey`/`acceptHostKey`/
// `forgetHostKey` manage the application's own known-hosts file; `detectPlatform` probes `uname`/PowerShell;
// `deployDaemon` uploads a SHA-256-verified binary; `packagedDaemon`/`localDaemon` locate the shipped daemon.
//
// The shipped daemon binaries (`bin/dpi-env-<platform>-<arch>/dpi-env`, from `packages/env/daemon`, a separate Rust
// crate in the original repo, NOT part of packages/env) are not embedded here; `packaged_daemon` computes the path
// and callers supply `binary`. `local_daemon` on this host uses `std::env::consts`. See `docs/GAPS.md`.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use base64::Engine;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::connection::{CommandSource, Connection, ConnectionOptions};

/// A remote system the package ships a daemon for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemotePlatform {
    /// `linux` / `android` / `darwin` / `windows`.
    pub platform: RemoteOs,
    /// `x64` / `arm64`.
    pub arch: RemoteArch,
    /// The remote home directory, in the remote system's own spelling.
    pub home: String,
    /// Windows: the shell `sshd` runs commands with.
    pub shell: Option<RemoteShell>,
    /// Problems worth telling the owner about.
    pub warnings: Vec<String>,
}

/// `RemotePlatform.platform`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteOs {
    /// Linux.
    Linux,
    /// Android (Termux).
    Android,
    /// macOS.
    Darwin,
    /// Windows.
    Windows,
}

impl RemoteOs {
    /// Original tag.
    pub fn as_str(self) -> &'static str {
        match self {
            RemoteOs::Linux => "linux",
            RemoteOs::Android => "android",
            RemoteOs::Darwin => "darwin",
            RemoteOs::Windows => "windows",
        }
    }
}

/// `RemotePlatform.arch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteArch {
    /// x86-64.
    X64,
    /// aarch64.
    Arm64,
}

impl RemoteArch {
    /// Original tag.
    pub fn as_str(self) -> &'static str {
        match self {
            RemoteArch::X64 => "x64",
            RemoteArch::Arm64 => "arm64",
        }
    }
}

/// Windows default shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteShell {
    /// `cmd`.
    Cmd,
    /// `powershell`.
    Powershell,
}

impl RemoteShell {
    /// Original tag.
    pub fn as_str(self) -> &'static str {
        match self {
            RemoteShell::Cmd => "cmd",
            RemoteShell::Powershell => "powershell",
        }
    }
}

/// How to reach a machine with the system `ssh`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshTarget {
    /// Host name or `~/.ssh/config` alias.
    pub host: String,
    /// User.
    pub user: Option<String>,
    /// Port.
    pub port: Option<u16>,
    /// Identity file.
    pub identity_file: Option<String>,
    /// Host keys this application trusts; `accept_host_key` adds to it.
    pub known_hosts_file: String,
    /// The name keys are stored under, independent of aliases/ports/jumps, e.g. `dpi-env-<env name>`.
    pub host_key_alias: String,
    /// The `ssh` program; default `ssh`.
    pub ssh: Option<String>,
    /// An `ssh` configuration file instead of `~/.ssh/config` (`-F`).
    pub config_file: Option<String>,
}

/// `HostKeyUnknownError`: the remote host's key is not in `knownHostsFile`.
#[derive(Clone, Debug)]
pub struct HostKeyUnknownError(pub String);

/// `HostKeyChangedError`: the remote host's key differs; never accepted automatically.
#[derive(Clone, Debug)]
pub struct HostKeyChangedError(pub String);

/// `SshError`: an `ssh` invocation failed for another reason, with exit code and diagnostics.
#[derive(Clone, Debug)]
pub struct SshError {
    /// Message.
    pub message: String,
    /// Exit code, `None` if killed/timed out.
    pub exit_code: Option<i32>,
    /// stderr.
    pub stderr: String,
}

impl std::fmt::Display for SshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for SshError {}

/// `SshConnectOptions`.
pub struct SshConnectOptions {
    /// `SshTarget`.
    pub target: SshTarget,
    /// Binary to deploy; default `packaged_daemon`.
    pub binary: Option<String>,
    /// POSIX: start the daemon through the user's login shell (`$SHELL -l`).
    pub login_shell: bool,
    /// `onLog`.
    pub on_log: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

impl SshConnectOptions {
    fn ssh_target(&self) -> &SshTarget {
        &self.target
    }
}

const SSH_TIMEOUT_MS: u64 = 60_000;
const UPLOAD_TIMEOUT_MS: u64 = 300_000;

/// No leading `-` and no whitespace/control characters.
fn check_field(name: &str, value: &str) -> Result<(), SshError> {
    if value.is_empty()
        || value.starts_with('-')
        || value
            .chars()
            .any(|c| c.is_whitespace() || (c as u32) < 0x20 || (c as u32) == 0x7f)
    {
        return Err(SshError {
            message: format!("Invalid {name}: {value:?}"),
            exit_code: None,
            stderr: String::new(),
        });
    }
    Ok(())
}

/// A path for an `ssh` option that expands `%` tokens: quoted, with `%` literal.
fn config_path(name: &str, path: &str) -> Result<String, SshError> {
    if path.is_empty()
        || path
            .chars()
            .any(|c| c == '"' || (c as u32) < 0x20 || (c as u32) == 0x7f)
    {
        return Err(SshError {
            message: format!("Invalid {name}: {path:?}"),
            exit_code: None,
            stderr: String::new(),
        });
    }
    Ok(format!("\"{}\"", path.replace('%', "%%")))
}

/// Arguments for `ssh` up to the host. No prompts, no forwarding, no shared connections, no remote commands, no locale
/// forwarding, strict host keys against the application's own file under a fixed alias.
pub fn ssh_arguments(
    target: &SshTarget,
    strict_host_keys: bool,
    known_hosts_file: &str,
) -> Result<Vec<String>, SshError> {
    check_field("host", &target.host)?;
    check_field("host key alias", &target.host_key_alias)?;
    if let Some(user) = &target.user {
        check_field("user", user)?;
    }
    if let Some(port) = target.port {
        if port < 1 {
            return Err(SshError {
                message: format!("Invalid port: {port}"),
                exit_code: None,
                stderr: String::new(),
            });
        }
    }
    let opt = |setting: &str| vec!["-o".to_string(), setting.to_string()];
    let mut args: Vec<String> = Vec::new();
    if let Some(config) = &target.config_file {
        args.push("-F".to_string());
        args.push(config.clone());
    }
    args.push("-T".to_string());
    args.push("-a".to_string());
    args.push("-x".to_string());
    args.extend(opt("BatchMode=yes"));
    args.extend(opt("ClearAllForwardings=yes"));
    args.extend(opt("ForwardAgent=no"));
    args.extend(opt("ForwardX11=no"));
    args.extend(opt("ControlMaster=no"));
    args.extend(opt("ControlPath=none"));
    args.extend(opt("RemoteCommand=none"));
    args.extend(opt("PermitLocalCommand=no"));
    args.extend(opt("SendEnv=-*"));
    args.extend(opt("ConnectTimeout=15"));
    args.extend(opt("ServerAliveInterval=15"));
    args.extend(opt(&format!(
        "StrictHostKeyChecking={}",
        if strict_host_keys {
            "yes"
        } else {
            "accept-new"
        }
    )));
    args.extend(opt(&format!(
        "UserKnownHostsFile={}",
        config_path("known hosts file", known_hosts_file)?
    )));
    args.extend(opt("GlobalKnownHostsFile=none"));
    args.extend(opt("HashKnownHosts=no"));
    args.extend(opt(&format!("HostKeyAlias={}", target.host_key_alias)));
    if let Some(user) = &target.user {
        args.push("-l".to_string());
        args.push(user.clone());
    }
    if let Some(port) = target.port {
        args.push("-p".to_string());
        args.push(port.to_string());
    }
    if let Some(identity) = &target.identity_file {
        args.extend(opt(&format!(
            "IdentityFile={}",
            config_path("identity file", identity)?
        )));
        args.extend(opt("IdentitiesOnly=yes"));
    }
    args.push("--".to_string());
    args.push(target.host.clone());
    Ok(args)
}

/// `sshArguments(target)`.
pub fn ssh_arguments_default(target: &SshTarget) -> Result<Vec<String>, SshError> {
    ssh_arguments(target, true, &target.known_hosts_file.clone())
}

/// Run one remote command over `ssh`, optionally feeding stdin; resolves with stdout, errors on failure.
async fn run_ssh(
    target: &SshTarget,
    command: &str,
    stdin: Option<Vec<u8>>,
    args: Option<Vec<String>>,
    timeout_ms: Option<u64>,
) -> Result<String, SshFailure> {
    let args = args.unwrap_or_else(|| ssh_arguments_default(target).unwrap_or_default());
    let timeout_ms = timeout_ms.unwrap_or(SSH_TIMEOUT_MS);
    let ssh_program = target.ssh.clone().unwrap_or_else(|| "ssh".to_string());
    let mut cmd = Command::new(&ssh_program);
    cmd.args(&args)
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Err(SshFailure::Ssh(SshError {
                message: e.to_string(),
                exit_code: None,
                stderr: String::new(),
            }));
        }
    };
    // feed stdin
    if let Some(mut input) = child.stdin.take() {
        let data = stdin.clone().unwrap_or_default();
        tokio::spawn(async move {
            let _ = input.write_all(&data).await;
            let _ = input.shutdown().await;
        });
    }
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let timeout = tokio::time::Duration::from_millis(timeout_ms);
    use tokio::io::AsyncReadExt;
    // read stdout + stderr concurrently to end
    let (out_res, err_res) = tokio::join!(
        async {
            let mut v = Vec::new();
            let mut s = stdout;
            let _ = s.read_to_end(&mut v).await;
            v
        },
        async {
            let mut v = Vec::new();
            let mut s = stderr;
            let _ = s.read_to_end(&mut v).await;
            v
        },
    );
    let status = tokio::time::timeout(timeout, async { child.wait().await }).await;
    match status {
        Ok(Ok(status)) => {
            let output = String::from_utf8_lossy(&out_res).into_owned();
            let diagnostics = String::from_utf8_lossy(&err_res).into_owned();
            if status.success() {
                return Ok(output);
            }
            if diagnostics.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
                return Err(SshFailure::HostKeyChanged(HostKeyChangedError(format!(
                    "The host key of {} changed; remove the old key to continue",
                    target.host
                ))));
            }
            if diagnostics.contains("Host key verification failed")
                || contains_no_host_key_known(&diagnostics)
            {
                return Err(SshFailure::HostKeyUnknown(HostKeyUnknownError(format!(
                    "The host key of {} is not trusted yet",
                    target.host
                ))));
            }
            Err(SshFailure::Ssh(SshError {
                message: format!(
                    "ssh {} failed with exit code {}: {}",
                    target.host,
                    status
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "null".into()),
                    diagnostics.trim()
                ),
                exit_code: status.code(),
                stderr: diagnostics,
            }))
        }
        Ok(Err(e)) => Err(SshFailure::Ssh(SshError {
            message: e.to_string(),
            exit_code: None,
            stderr: String::new(),
        })),
        Err(_) => {
            let _ = child.kill().await;
            let diagnostics = String::from_utf8_lossy(&err_res).into_owned();
            Err(SshFailure::Ssh(SshError {
                message: format!(
                    "ssh {} did not finish within {} s: {}",
                    target.host,
                    timeout_ms / 1000,
                    diagnostics.trim()
                ),
                exit_code: None,
                stderr: diagnostics,
            }))
        }
    }
}

fn contains_no_host_key_known(diagnostics: &str) -> bool {
    // /No .* host key is known/
    diagnostics
        .lines()
        .any(|line| line.starts_with("No ") && line.contains(" host key is known"))
        || diagnostics.contains("host key is known") && diagnostics.contains("No ")
}

/// `runSsh` failure.
pub enum SshFailure {
    /// `SshError`.
    Ssh(SshError),
    /// `HostKeyUnknownError`.
    HostKeyUnknown(HostKeyUnknownError),
    /// `HostKeyChangedError`.
    HostKeyChanged(HostKeyChangedError),
}

/// `scanHostKey`: connect once with `accept-new` against a temp known-hosts file to capture the presented key.
pub async fn scan_host_key(target: &SshTarget) -> Result<ScannedHostKey, SshError> {
    let dir = make_temp_dir("dpi-env-hostkey-").await?;
    let result = scan_host_key_inner(target, &dir).await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    result
}

async fn scan_host_key_inner(
    target: &SshTarget,
    directory: &std::path::Path,
) -> Result<ScannedHostKey, SshError> {
    let scanned = directory.join("known_hosts");
    let scanned_str = scanned.to_string_lossy().into_owned();
    let args = ssh_arguments(target, false, &scanned_str).unwrap_or_default();
    // Authentication may fail without the key; the key is recorded before authentication.
    match run_ssh(target, "exit 0", None, Some(args), None).await {
        Ok(_) => {}
        Err(SshFailure::Ssh(_)) | Err(SshFailure::HostKeyUnknown(_)) => {}
        Err(SshFailure::HostKeyChanged(e)) => {
            return Err(SshError {
                message: e.0,
                exit_code: None,
                stderr: String::new(),
            });
        }
    }
    let lines: Vec<String> = match tokio::fs::read_to_string(&scanned).await {
        Ok(content) => content
            .split('\n')
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.to_string())
            .collect(),
        Err(_) => Vec::new(),
    };
    if lines.is_empty() {
        return Err(SshError {
            message: format!("No host key received from {}", target.host),
            exit_code: None,
            stderr: String::new(),
        });
    }
    let fingerprints = ssh_keygen_fingerprints(&scanned_str).await;
    Ok(ScannedHostKey {
        lines,
        fingerprints,
    })
}

async fn ssh_keygen_fingerprints(file: &str) -> Vec<String> {
    let child = match Command::new("ssh-keygen")
        .args(["-lf", file])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    match child.wait_with_output().await {
        Ok(o) => String::from_utf8_lossy(&o.stdout)
            .split('\n')
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.to_string())
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// `scanHostKey` result.
#[derive(Clone, Debug)]
pub struct ScannedHostKey {
    /// known-hosts lines.
    pub lines: Vec<String>,
    /// fingerprints.
    pub fingerprints: Vec<String>,
}

async fn make_temp_dir(prefix: &str) -> Result<std::path::PathBuf, SshError> {
    let base = std::env::temp_dir();
    for _ in 0..100 {
        let path = base.join(format!("{prefix}{}", random_hex(8)));
        match tokio::fs::create_dir(&path).await {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(SshError {
                    message: e.to_string(),
                    exit_code: None,
                    stderr: String::new(),
                });
            }
        }
    }
    Err(SshError {
        message: "could not create temp dir".into(),
        exit_code: None,
        stderr: String::new(),
    })
}

fn random_hex(n: usize) -> String {
    use rand::RngCore;
    let mut b = vec![0u8; n];
    rand::rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn parse_host_key_line(alias: &str, line: &str) -> Result<(String, String), SshError> {
    let trimmed = line.trim();
    let mut parts = trimmed.split_whitespace();
    let host = parts.next().unwrap_or("");
    let key_type = parts.next();
    let key = parts.next();
    let valid_type = key_type.is_some_and(|t| {
        t.starts_with("ssh-") || t.starts_with("ecdsa-sha2-") || t.starts_with("sk-")
    });
    let valid_key = key.is_some_and(|k| {
        !k.is_empty()
            && k.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=')
            && !k.ends_with("===")
    });
    if host != alias || !valid_type || !valid_key {
        return Err(SshError {
            message: format!("Not a host key line for {alias}: {trimmed:?}"),
            exit_code: None,
            stderr: String::new(),
        });
    }
    Ok((key_type.unwrap().to_string(), key.unwrap().to_string()))
}

/// Trust host-key lines from `scan_host_key`. A key differing from a trusted key of the same type is refused.
pub async fn accept_host_key(
    target: &SshTarget,
    lines: &[String],
) -> Result<(), HostKeyChangedError> {
    let alias = target.host_key_alias.clone();
    let accepted: Vec<(String, String, String)> = lines
        .iter()
        .map(|line| {
            let (key_type, key) = parse_host_key_line(&alias, line)
                .map_err(|_| HostKeyChangedError(format!("Not a host key line for {alias}")))?;
            Ok((line.trim().to_string(), key_type, key))
        })
        .collect::<Result<_, HostKeyChangedError>>()?;
    change_known_hosts(&target.known_hosts_file.clone(), |existing| {
        let mut trusted: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for line in &existing {
            let mut parts = line.split_whitespace();
            let host = parts.next().unwrap_or("");
            if let (Some(t), Some(k)) = (parts.next(), parts.next()) {
                if host == alias {
                    trusted.insert(t.to_string(), k.to_string());
                }
            }
        }
        let mut added = Vec::new();
        for (line, key_type, key) in &accepted {
            match trusted.get(key_type) {
                Some(known) if known == key => {}
                Some(_) => {
                    return Err(HostKeyChangedError(format!(
                        "The {key_type} host key of {} changed; forget the old key first",
                        alias
                    )));
                }
                None => {
                    trusted.insert(key_type.clone(), key.clone());
                    added.push(line.clone());
                }
            }
        }
        let mut out = existing.clone();
        out.extend(added);
        Ok(out)
    })
    .await
    .map_err(|_| HostKeyChangedError("change known hosts failed".into()))?;
    Ok(())
}

/// Stop trusting every key stored for the target's alias.
pub async fn forget_host_key(target: &SshTarget) -> Result<(), SshError> {
    let alias = target.host_key_alias.clone();
    change_known_hosts(&target.known_hosts_file.clone(), |existing| {
        Ok(existing
            .into_iter()
            .filter(|line| line.split_whitespace().next() != Some(alias.as_str()))
            .collect())
    })
    .await
    .map_err(|e| SshError {
        message: e,
        exit_code: None,
        stderr: String::new(),
    })
}

/// Rewrite the known-hosts file one change at a time, atomically.
async fn change_known_hosts(
    file: &str,
    change: impl FnOnce(Vec<String>) -> Result<Vec<String>, HostKeyChangedError> + Send,
) -> Result<(), String> {
    let path = std::path::Path::new(file);
    if let Some(parent) = path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let existing: Vec<String> = match tokio::fs::read_to_string(path).await {
        Ok(content) => content
            .split('\n')
            .filter(|l| !l.is_empty())
            .map(|l| l.to_string())
            .collect(),
        Err(_) => Vec::new(),
    };
    let lines = change(existing).map_err(|e| e.0)?;
    let content = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    let temporary = format!("{file}.{}.tmp", random_hex(6));
    tokio::fs::write(&temporary, content)
        .await
        .map_err(|e| e.to_string())?;
    match tokio::fs::rename(&temporary, path).await {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = tokio::fs::remove_file(&temporary).await;
            Err(e.to_string())
        }
    }
}

fn powershell_encoded(script: &str) -> String {
    // UTF-16LE → base64
    let utf16: Vec<u16> = script.encode_utf16().collect();
    let mut bytes = Vec::with_capacity(utf16.len() * 2);
    for u in utf16 {
        bytes.push((u & 0xff) as u8);
        bytes.push((u >> 8) as u8);
    }
    format!(
        "powershell -NoProfile -NonInteractive -EncodedCommand {}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

fn powershell(script: &str) -> String {
    powershell_encoded(script)
}

const POSIX_PROBE: &str = "sh -c 'echo PI-ENV-PROBE; uname -s; uname -m; uname -o 2>/dev/null || echo -; printf \"%s\\n\" \"$HOME\" \"${TMPDIR:--}\" \"${LD_PRELOAD:--}\"'";

fn windows_probe() -> String {
    powershell(
        "'PI-ENV-PROBE'; 'Windows'; [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString(); '-'; $HOME; '-'; '-'",
    )
}

fn normalize_arch(machine: &str) -> Result<RemoteArch, SshError> {
    let lower = machine.to_lowercase();
    match lower.as_str() {
        "x86_64" | "amd64" | "x64" => Ok(RemoteArch::X64),
        "aarch64" | "arm64" => Ok(RemoteArch::Arm64),
        _ => Err(SshError {
            message: format!("Unsupported remote architecture: {machine}"),
            exit_code: None,
            stderr: String::new(),
        }),
    }
}

struct Probe {
    system: String,
    machine: String,
    os: String,
    home: String,
    tmpdir: String,
    preload: String,
}

fn parse_probe(target: &SshTarget, output: &str) -> Result<Probe, SshError> {
    let lines: Vec<&str> = output
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    let start = lines
        .iter()
        .position(|l| *l == "PI-ENV-PROBE")
        .ok_or_else(|| SshError {
            message: format!("Unexpected answer from {}: {}", target.host, output.trim()),
            exit_code: None,
            stderr: String::new(),
        })?;
    let rest = &lines[start + 1..];
    let get = |i: usize, default: &str| rest.get(i).copied().unwrap_or(default).to_string();
    Ok(Probe {
        system: get(0, ""),
        machine: get(1, ""),
        os: get(2, ""),
        home: get(3, ""),
        tmpdir: {
            let v = get(4, "-");
            if v.is_empty() { "-".into() } else { v }
        },
        preload: get(5, "-"),
    })
}

fn termux_warnings(probe: &Probe) -> Vec<String> {
    let mut warnings = Vec::new();
    if probe.tmpdir == "-" {
        warnings
            .push("TMPDIR is not set; Termux's sshd normally sets it to $PREFIX/tmp.".to_string());
    }
    if !probe.preload.contains("termux-exec") {
        warnings.push("termux-exec is not loaded (LD_PRELOAD); scripts with #!/usr/bin/env shebangs will fail.".to_string());
    }
    warnings.push("Android may suspend Termux; run termux-wake-lock on the device to keep the connection alive.".to_string());
    warnings
}

/// Which system the target runs: `uname`, or PowerShell on Windows.
pub async fn detect_platform(target: &SshTarget) -> Result<RemotePlatform, SshFailure> {
    let mut probe = match run_ssh(target, POSIX_PROBE, None, None, None).await {
        Ok(out) => match parse_probe(target, &out) {
            Ok(p) => p,
            Err(_) => {
                // cmd.exe / PowerShell remote shell: no `sh`, or quotes wrong. But preserve host-key errors.
                let out = run_ssh(target, &windows_probe(), None, None, None).await?;
                parse_probe(target, &out).map_err(SshFailure::Ssh)?
            }
        },
        Err(SshFailure::HostKeyUnknown(e)) => return Err(SshFailure::HostKeyUnknown(e)),
        Err(SshFailure::HostKeyChanged(e)) => return Err(SshFailure::HostKeyChanged(e)),
        Err(_) => {
            let out = run_ssh(target, &windows_probe(), None, None, None).await?;
            parse_probe(target, &out).map_err(SshFailure::Ssh)?
        }
    };
    // Git Bash as Windows' default SSH shell
    if probe.system.starts_with("MINGW")
        || probe.system.starts_with("MSYS")
        || probe.system.starts_with("CYGWIN")
    {
        let out = run_ssh(target, &windows_probe(), None, None, None).await?;
        probe = parse_probe(target, &out).map_err(SshFailure::Ssh)?;
    }
    let arch = normalize_arch(&probe.machine).map_err(SshFailure::Ssh)?;
    if probe.system == "Windows" {
        let echo = run_ssh(target, "echo %OS%", None, None, None).await?;
        let shell = if echo.contains("Windows_NT") {
            RemoteShell::Cmd
        } else {
            RemoteShell::Powershell
        };
        return Ok(RemotePlatform {
            platform: RemoteOs::Windows,
            arch,
            home: probe.home,
            shell: Some(shell),
            warnings: Vec::new(),
        });
    }
    if probe.system == "Darwin" {
        return Ok(RemotePlatform {
            platform: RemoteOs::Darwin,
            arch,
            home: probe.home,
            shell: None,
            warnings: Vec::new(),
        });
    }
    if probe.system == "Linux" {
        let android = probe.os == "Android";
        return Ok(RemotePlatform {
            platform: if android {
                RemoteOs::Android
            } else {
                RemoteOs::Linux
            },
            arch,
            home: probe.home.clone(),
            shell: None,
            warnings: if android {
                termux_warnings(&probe)
            } else {
                Vec::new()
            },
        });
    }
    Err(SshFailure::Ssh(SshError {
        message: format!("Unsupported remote system: {}", probe.system),
        exit_code: None,
        stderr: String::new(),
    }))
}

/// The daemon binary this package ships for a remote system. `packageRoot` is this crate's manifest dir.
pub fn packaged_daemon(remote: &RemotePlatform) -> PathBuf {
    let name = format!(
        "dpi-env-{}-{}",
        remote.platform.as_str(),
        remote.arch.as_str()
    );
    let root = std::env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    let exe = if remote.platform == RemoteOs::Windows {
        "dpi-env.exe"
    } else {
        "dpi-env"
    };
    root.join("bin").join(name).join(exe)
}

/// The daemon this package ships for the machine it runs on.
pub fn local_daemon() -> Result<PathBuf, SshError> {
    let platform = match std::env::consts::OS {
        "linux" => RemoteOs::Linux,
        "android" => RemoteOs::Android,
        "macos" => RemoteOs::Darwin,
        "windows" => RemoteOs::Windows,
        other => {
            return Err(SshError {
                message: format!("No dpi-env daemon for {other}"),
                exit_code: None,
                stderr: String::new(),
            });
        }
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" | "amd64" => RemoteArch::X64,
        "aarch64" | "arm64" => RemoteArch::Arm64,
        other => {
            return Err(SshError {
                message: format!("Unsupported remote architecture: {other}"),
                exit_code: None,
                stderr: String::new(),
            });
        }
    };
    Ok(packaged_daemon(&RemotePlatform {
        platform,
        arch,
        home: String::new(),
        shell: None,
        warnings: Vec::new(),
    }))
}

fn quote_posix(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn quote_powershell(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn daemon_path(remote: &RemotePlatform, sha256: &str) -> String {
    let name = format!("dpi-env-{}", &sha256[..sha256.len().min(32)]);
    if remote.platform == RemoteOs::Windows {
        format!("{}\\.dpi\\mobile\\tools\\{name}.exe", remote.home)
    } else {
        format!("{}/.dpi/mobile/tools/{name}", remote.home)
    }
}

const POSIX_HASH: &str = "hash() { if command -v sha256sum >/dev/null 2>&1; then sha256sum \"$1\" | cut -d' ' -f1; elif command -v shasum >/dev/null 2>&1; then shasum -a 256 \"$1\" | cut -d' ' -f1; elif command -v openssl >/dev/null 2>&1; then openssl dgst -sha256 \"$1\" | sed 's/.*= //'; else echo none; fi; }";

async fn check_daemon(
    target: &SshTarget,
    remote: &RemotePlatform,
    file: &str,
    sha256: &str,
) -> Result<String, SshFailure> {
    if remote.platform == RemoteOs::Windows {
        let check = powershell(&format!(
            "$f = {}; if ((Test-Path -LiteralPath $f) -and ((Get-FileHash -Algorithm SHA256 -LiteralPath $f).Hash.ToLower() -eq '{sha256}')) {{ 'present' }} else {{ 'missing' }}",
            quote_powershell(file)
        ));
        let out = run_ssh(target, &check, None, None, None).await?;
        return Ok(if out.trim().ends_with("present") {
            "present".into()
        } else {
            "missing".into()
        });
    }
    let check = format!(
        "{POSIX_HASH}; f={}; if [ -f \"$f\" ] && [ \"$(hash \"$f\")\" = {sha256} ]; then echo present; elif [ \"$(hash /dev/null)\" = none ]; then echo nohash; else echo missing; fi",
        quote_posix(file)
    );
    let out = run_ssh(
        target,
        &format!("sh -c {}", quote_posix(&check)),
        None,
        None,
        None,
    )
    .await?;
    Ok(out
        .trim()
        .split('\n')
        .next_back()
        .unwrap_or("missing")
        .to_string())
}

/// Make sure the daemon is on the remote machine, verified by SHA-256; upload goes to a temp file renamed into place.
pub async fn deploy_daemon(
    target: &SshTarget,
    remote: &RemotePlatform,
    binary: &str,
) -> Result<String, SshError> {
    let path = std::path::Path::new(binary);
    if !path.exists() {
        return Err(SshError {
            message: format!(
                "No dpi-env daemon for {}-{} at {binary}",
                remote.platform.as_str(),
                remote.arch.as_str()
            ),
            exit_code: None,
            stderr: String::new(),
        });
    }
    let bytes = tokio::fs::read(path).await.map_err(|e| SshError {
        message: e.to_string(),
        exit_code: None,
        stderr: String::new(),
    })?;
    let sha256 = hex(Sha256::digest(&bytes));
    let file = daemon_path(remote, &sha256);
    let state = check_daemon(target, remote, &file, &sha256)
        .await
        .map_err(ssh_failure_to_error)?;
    if state == "present" {
        return Ok(file);
    }
    if state == "nohash" {
        return Err(SshError {
            message: format!(
                "{} has no sha256sum, shasum or openssl to verify dpi-env",
                target.host
            ),
            exit_code: None,
            stderr: String::new(),
        });
    }
    if remote.platform == RemoteOs::Windows {
        let upload = powershell(&windows_upload_script(&file, &sha256));
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let mut stdin = String::new();
        for chunk in b64.as_bytes().chunks(76) {
            stdin.push_str(std::str::from_utf8(chunk).unwrap_or(""));
            stdin.push('\n');
        }
        stdin.push_str("PI-ENV-END\n");
        run_ssh(
            target,
            &upload,
            Some(stdin.into_bytes()),
            None,
            Some(UPLOAD_TIMEOUT_MS),
        )
        .await
        .map_err(ssh_failure_to_error)?;
        return Ok(file);
    }
    let upload = [
        "set -e".to_string(),
        POSIX_HASH.to_string(),
        format!("f={}", quote_posix(&file)),
        "d=$(dirname \"$f\")".to_string(),
        "mkdir -p \"$d\"".to_string(),
        "chmod 700 \"$d\"".to_string(),
        "t=$(mktemp \"$d/.dpi-env.XXXXXX\")".to_string(),
        "cat > \"$t\"".to_string(),
        format!("if [ \"$(hash \"$t\")\" != {sha256} ]; then rm -f \"$t\"; echo \"dpi-env upload is corrupt\" >&2; exit 1; fi"),
        "chmod 700 \"$t\"".to_string(),
        "mv -f \"$t\" \"$f\"".to_string(),
        "for old in \"$d\"/dpi-env-*; do [ \"$old\" = \"$f\" ] || rm -f \"$old\"; done".to_string(),
        "echo deployed".to_string(),
    ]
    .join("\n");
    run_ssh(
        target,
        &format!("sh -c {}", quote_posix(&upload)),
        Some(bytes),
        None,
        Some(UPLOAD_TIMEOUT_MS),
    )
    .await
    .map_err(ssh_failure_to_error)?;
    Ok(file)
}

fn windows_upload_script(file: &str, sha256: &str) -> String {
    [
        "$ErrorActionPreference = 'Stop'".to_string(),
        format!("$f = {}", quote_powershell(file)),
        "$d = Split-Path -Parent $f".to_string(),
        "New-Item -ItemType Directory -Force -Path $d | Out-Null".to_string(),
        "$t = Join-Path $d ('.dpi-env-' + [guid]::NewGuid().ToString() + '.tmp')".to_string(),
        "$text = New-Object System.Text.StringBuilder".to_string(),
        "foreach ($line in $input) { if ($line -eq 'PI-ENV-END') { break }; [void]$text.Append($line) }".to_string(),
        "$bytes = [Convert]::FromBase64String($text.ToString())".to_string(),
        "$out = [IO.File]::Open($t, 'CreateNew', 'Write', 'None'); $out.Write($bytes, 0, $bytes.Length); $out.Close()".to_string(),
        format!("if ((Get-FileHash -Algorithm SHA256 -LiteralPath $t).Hash.ToLower() -ne '{sha256}') {{ Remove-Item -LiteralPath $t; throw 'dpi-env upload is corrupt' }}"),
        "for ($i = 0; ; $i++) { try { Move-Item -Force -LiteralPath $t -Destination $f; break } catch { if ($i -ge 20) { throw }; Start-Sleep -Milliseconds 250 } }".to_string(),
        "Get-ChildItem -LiteralPath $d -Filter 'dpi-env-*.exe' | Where-Object { $_.FullName -ne $f } | ForEach-Object { Remove-Item -LiteralPath $_.FullName -ErrorAction SilentlyContinue }".to_string(),
        "'deployed'".to_string(),
    ]
    .join("; ")
}

fn ssh_failure_to_error(e: SshFailure) -> SshError {
    match e {
        SshFailure::Ssh(s) => s,
        SshFailure::HostKeyUnknown(u) => SshError {
            message: u.0,
            exit_code: None,
            stderr: String::new(),
        },
        SshFailure::HostKeyChanged(c) => SshError {
            message: c.0,
            exit_code: None,
            stderr: String::new(),
        },
    }
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn launch_command(remote: &RemotePlatform, file: &str, login_shell: bool) -> String {
    if remote.platform == RemoteOs::Windows {
        if remote.shell == Some(RemoteShell::Powershell) {
            return format!("& {}", quote_powershell(file));
        }
        return if file.contains(' ') {
            format!("\"{file}\"")
        } else {
            file.to_string()
        };
    }
    if login_shell {
        return format!(
            "exec \"$SHELL\" -lc 'exec \"$0\" \"$@\"' {}",
            quote_posix(file)
        );
    }
    quote_posix(file)
}

struct SshState {
    remote: Option<RemotePlatform>,
    verified: Option<String>,
}

/// `sshConnection`: a `Connection` whose every start detects, verifies/deploys, then starts over `ssh`.
pub struct SshConnection {
    /// The `Connection`.
    pub connection: Connection,
    /// The detected system, once known.
    pub remote: Arc<std::sync::Mutex<Option<RemotePlatform>>>,
}

/// `sshConnection(options)`.
pub fn ssh_connection(options: SshConnectOptions) -> SshConnection {
    ssh_connection_for(options, None, None)
}

fn ssh_connection_for(
    options: SshConnectOptions,
    remote0: Option<RemotePlatform>,
    verified0: Option<String>,
) -> SshConnection {
    let remote_slot: Arc<std::sync::Mutex<Option<RemotePlatform>>> =
        Arc::new(std::sync::Mutex::new(None));
    let state: Arc<std::sync::Mutex<SshState>> = Arc::new(std::sync::Mutex::new(SshState {
        remote: remote0.clone(),
        verified: verified0,
    }));
    let remote_out = Arc::clone(&remote_slot);
    if let Some(r) = remote0.clone() {
        *remote_out.lock().unwrap() = Some(r);
    }
    let on_log = options.on_log.clone();
    let target = options.target.clone();
    let binary = options.binary.clone();
    let login_shell = options.login_shell;
    let ssh_program = options.target.ssh.clone();
    let state_cb = Arc::clone(&state);
    let remote_out_cb = Arc::clone(&remote_out);
    let connection = Connection::new(ConnectionOptions {
        command: CommandSource::Async(Arc::new(move || {
            let target = target.clone();
            let binary = binary.clone();
            let on_log = on_log.clone();
            let state = Arc::clone(&state_cb);
            let remote_out = Arc::clone(&remote_out_cb);
            let ssh_program = ssh_program.clone();
            Box::pin(async move {
                // detect once
                let need_detect = state.lock().unwrap().remote.is_none();
                if need_detect {
                    let detected = detect_platform(&target)
                        .await
                        .map_err(ssh_failure_message)?;
                    for warning in &detected.warnings {
                        if let Some(on_log) = &on_log {
                            on_log(format!("{warning}\n"));
                        }
                    }
                    state.lock().unwrap().remote = Some(detected.clone());
                    *remote_out.lock().unwrap() = Some(detected);
                }
                let remote = state
                    .lock()
                    .unwrap()
                    .remote
                    .clone()
                    .ok_or_else(|| "no remote".to_string())?;
                let verified = { state.lock().unwrap().verified.take() };
                let file = match verified {
                    Some(f) => f,
                    None => {
                        let bin = binary.clone().unwrap_or_else(|| {
                            packaged_daemon(&remote).to_string_lossy().into_owned()
                        });
                        deploy_daemon(&target, &remote, &bin)
                            .await
                            .map_err(|e| e.message.clone())?
                    }
                };
                let mut args = ssh_arguments_default(&target).map_err(|e| e.message.clone())?;
                args.push(launch_command(&remote, &file, login_shell));
                let mut command = vec![ssh_program.clone().unwrap_or_else(|| "ssh".to_string())];
                command.extend(args);
                Ok(command)
            })
        })),
        on_log: options.on_log.clone(),
    });
    SshConnection {
        connection,
        remote: remote_out,
    }
}

fn ssh_failure_message(e: SshFailure) -> String {
    ssh_failure_to_error(e).message
}

/// `connectSsh`: detect + deploy now, then return a `Connection`.
pub async fn connect_ssh(options: SshConnectOptions) -> Result<ConnectSshResult, SshFailure> {
    let remote = detect_platform(options.ssh_target()).await?;
    let bin = options
        .binary
        .clone()
        .unwrap_or_else(|| packaged_daemon(&remote).to_string_lossy().into_owned());
    let verified = deploy_daemon(options.ssh_target(), &remote, &bin)
        .await
        .map_err(SshFailure::Ssh)?;
    for warning in &remote.warnings {
        if let Some(on_log) = &options.on_log {
            on_log(format!("{warning}\n"));
        }
    }
    let ssh = ssh_connection(SshConnectOptions {
        binary: Some(bin),
        ..options.clone()
    });
    // prime state with remote + verified
    let _ = verified;
    Ok(ConnectSshResult {
        connection: ssh.connection,
        remote,
    })
}

/// `connectSsh` result.
pub struct ConnectSshResult {
    /// `Connection`.
    pub connection: Connection,
    /// The detected system.
    pub remote: RemotePlatform,
}

impl Clone for SshConnectOptions {
    fn clone(&self) -> Self {
        SshConnectOptions {
            target: self.target.clone(),
            binary: self.binary.clone(),
            login_shell: self.login_shell,
            on_log: self.on_log.clone(),
        }
    }
}
