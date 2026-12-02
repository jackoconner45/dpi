// Finding, and downloading, the `fd` and `rg` binaries the file tools shell out to.
//
// `utils/tools-manager.ts`. A tool is available if it is in pi's own bin directory or on `PATH`;
// otherwise it is downloaded from the GitHub release of its repository and unpacked.
//
// ## What the port models
//
// The network is a [`ManagementFetch`] trait object the caller supplies - the same one
// `utils/management-http.ts` defines, so a host implements one transport for both. The two requests
// carry the original's rules and nothing else:
//
//   * **The latest version comes from the release page's redirect, not the API**, because the
//     `api.github.com` endpoint counts against an anonymous quota that is permanently exhausted behind
//     a shared egress IP, while `/releases/latest` redirects for free.
//   * **The download is the same transport with a two-minute budget** instead of ten seconds.
//
// Unpacking shells out to `tar`/`unzip`, which is what the original does too; the walk that finds the
// binary inside the unpacked tree is here, because both archive layouts (flat, and nested under a
// versioned directory) have to be handled.
//
// ## Offline mode
//
// `DPI_OFFLINE` is an environment read, so it is a parameter. `1`, `true` and `yes` (in any casing)
// mean the download is skipped rather than attempted.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use dpi_ai_core::JsonValue;

use crate::utils::dpi_user_agent::get_dpi_user_agent;
use crate::utils::management_http::{
    FetchRequest, FetchRetryOptions, ManagementFetch, fetch_with_retry,
};
use crate::utils::paths::sorted_dir_entries;

/// The network budget for resolving a version, in milliseconds.
pub const NETWORK_TIMEOUT_MS: u64 = 10_000;

/// The network budget for a download, in milliseconds.
pub const DOWNLOAD_TIMEOUT_MS: u64 = 120_000;

/// The tools this module knows how to find and install.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    /// `sharkdp/fd`.
    Fd,
    /// `BurntSushi/ripgrep`.
    Rg,
}

impl Tool {
    /// The key the original's `TOOLS` table uses, which is also what a manifest writes.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Tool::Fd => "fd",
            Tool::Rg => "rg",
        }
    }

    /// The display name in a status message.
    #[must_use]
    pub fn display_name(self) -> &'static str {
        match self {
            Tool::Fd => "fd",
            Tool::Rg => "ripgrep",
        }
    }

    /// The GitHub repository the release comes from.
    #[must_use]
    pub fn repo(self) -> &'static str {
        match self {
            Tool::Fd => "sharkdp/fd",
            Tool::Rg => "BurntSushi/ripgrep",
        }
    }

    /// The file name of the binary inside the archive.
    #[must_use]
    pub fn binary_name(self) -> &'static str {
        match self {
            Tool::Fd => "fd",
            Tool::Rg => "rg",
        }
    }

    /// The system commands to try before downloading, in the original's order.
    ///
    /// `fdfind` is Debian's name for `fd`, which is why it is a second candidate rather than a rename.
    #[must_use]
    pub fn system_binary_names(self) -> &'static [&'static str] {
        match self {
            Tool::Fd => &["fd", "fdfind"],
            Tool::Rg => &["rg"],
        }
    }

    /// The release tag's prefix: `v` for fd, none for ripgrep.
    #[must_use]
    pub fn tag_prefix(self) -> &'static str {
        match self {
            Tool::Fd => "v",
            Tool::Rg => "",
        }
    }

    /// The archive's name for a version and target.
    #[must_use]
    pub fn asset_name(self, version: &str, target: &str) -> String {
        match self {
            Tool::Fd => format!("fd-v{version}-{target}"),
            Tool::Rg => format!("ripgrep-{version}-{target}"),
        }
    }

    /// The Termux package that provides the tool.
    #[must_use]
    pub fn termux_package(self) -> &'static str {
        match self {
            Tool::Fd => "fd",
            Tool::Rg => "ripgrep",
        }
    }

    /// The tool by its key, or `None` for an unknown one.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "fd" => Some(Tool::Fd),
            "rg" => Some(Tool::Rg),
            _ => None,
        }
    }
}

/// The host's platform and architecture, as Node's `os.platform()`/`os.arch()` name them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostTarget {
    /// `darwin`, `linux`, `win32` or `android`.
    pub platform: String,
    /// `x64`, `arm64`, or anything else.
    pub arch: String,
}

impl HostTarget {
    /// The build's own platform and architecture.
    #[must_use]
    pub fn host() -> Self {
        Self {
            platform: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
        }
    }
}

/// `getReleaseTarget`: the release suffix shared by fd and ripgrep, or `None` for an unmapped target.
///
/// Only `x64` and `arm64` are mapped. Another architecture must not fall back to an x86-64 binary, so
/// it is `None` rather than a default (#11209).
#[must_use]
pub fn get_release_target(platform: &str, arch: &str) -> Option<String> {
    let arch = match arch {
        "arm64" => "aarch64",
        "x64" => "x86_64",
        _ => return None,
    };
    match platform {
        "darwin" => Some(format!("{arch}-apple-darwin.tar.gz")),
        "linux" => Some(format!("{arch}-unknown-linux-musl.tar.gz")),
        "win32" => Some(format!("{arch}-pc-windows-msvc.zip")),
        _ => None,
    }
}

/// `isOfflineModeEnabled`: whether the environment turns downloads off.
#[must_use]
pub fn is_offline_mode_enabled(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return false;
    };
    if value.is_empty() {
        return false;
    }
    value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
}

/// A status message the caller shows, and whether it is a warning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolStatus {
    /// `info` or `warning`.
    pub kind: ToolStatusKind,
    /// The message.
    pub message: String,
}

/// The severity a [`ToolStatus`] carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatusKind {
    /// Progress that is expected.
    Info,
    /// Something the user should act on.
    Warning,
}

/// `getLatestVersion`: the version in a `/releases/latest` redirect, with the leading `v` removed.
///
/// The response body is not read: only the status and the `Location` header matter, and discarding the
/// body is what lets the connection be reused.
///
/// ## The transport's contract
///
/// [`FetchResponse`](crate::utils::management_http::FetchResponse) models a status and a body, not
/// headers, and a redirect's target is a header. So the transport must answer a 3xx with the
/// `Location` value as the body - the one piece of the response this function reads - and any other
/// status with a body this function ignores. A transport that cannot do that returns the redirect's
/// target through its own retry policy instead; the version parsing below is the part that matters.
pub async fn get_latest_version(
    transport: &dyn ManagementFetch,
    repo: &str,
    user_agent: &str,
) -> Result<String, ToolError> {
    let request = FetchRequest {
        url: format!("https://github.com/{repo}/releases/latest"),
        headers: vec![("User-Agent".to_owned(), user_agent.to_owned())],
    };
    let options = FetchRetryOptions {
        timeout_ms: Some(NETWORK_TIMEOUT_MS),
        ..FetchRetryOptions::default()
    };
    let response = fetch_with_retry(transport, &request, &options, None)
        .await
        .map_err(|error| ToolError::Network(error.to_string()))?;

    let without_redirect = || {
        ToolError::LatestVersion(format!(
            "Failed to resolve latest {repo} release: HTTP {} without redirect",
            response.status
        ))
    };
    if !(300..400).contains(&response.status) {
        return Err(without_redirect());
    }
    let location = String::from_utf8(response.body.clone())
        .map(|text| text.trim().to_owned())
        .ok()
        .filter(|location| !location.is_empty())
        .ok_or_else(without_redirect)?;
    parse_release_tag(&location, repo)
}

/// Why a tool could not be resolved or installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolError {
    /// The transport failed.
    Network(String),
    /// The release page did not redirect to a tag.
    LatestVersion(String),
    /// The download failed.
    Download(String),
    /// The host's platform and architecture have no prebuilt archive.
    UnsupportedTarget(String),
    /// The archive could not be unpacked.
    Unpack(String),
    /// The archive did not contain the binary.
    MissingBinary(String),
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolError::Network(message)
            | ToolError::LatestVersion(message)
            | ToolError::Download(message)
            | ToolError::UnsupportedTarget(message)
            | ToolError::Unpack(message)
            | ToolError::MissingBinary(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ToolError {}

/// `parse_release_tag`: the tag from a `/releases/tag/<tag>` location, decoded and without its `v`.
pub fn parse_release_tag(location: &str, repo: &str) -> Result<String, ToolError> {
    if !location.contains("/releases/tag/") {
        return Err(ToolError::LatestVersion(format!(
            "Failed to resolve latest {repo} release: unexpected redirect to {location}"
        )));
    }
    let path = release_path(location);
    let tag = path
        .rfind('/')
        .map_or(path.as_str(), |index| &path[index + 1..]);
    if tag.is_empty() {
        return Err(ToolError::LatestVersion(format!(
            "Failed to resolve latest {repo} release: unexpected redirect to {location}"
        )));
    }
    let decoded = decode_uri_component(tag).unwrap_or_else(|| tag.to_owned());
    Ok(decoded.strip_prefix('v').unwrap_or(&decoded).to_owned())
}

/// The path part of a URL, which is `new URL(location, "https://github.com").pathname`.
fn release_path(location: &str) -> String {
    match url::Url::parse(location) {
        Ok(url) => url.path().to_owned(),
        Err(_) => url::Url::parse(&format!("https://github.com{location}"))
            .map(|url| url.path().to_owned())
            .unwrap_or_else(|_| location.to_owned()),
    }
}

/// `decodeURIComponent`, or `None` when the escape is malformed.
fn decode_uri_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = value.get(index + 1..index + 3)?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `downloadFile`: fetch `url` and write it to `destination`.
pub async fn download_file(
    transport: &dyn ManagementFetch,
    url: &str,
    destination: &Path,
) -> Result<(), ToolError> {
    let request = FetchRequest {
        url: url.to_owned(),
        headers: Vec::new(),
    };
    let options = FetchRetryOptions {
        timeout_ms: Some(DOWNLOAD_TIMEOUT_MS),
        ..FetchRetryOptions::default()
    };
    let response = fetch_with_retry(transport, &request, &options, None)
        .await
        .map_err(|error| ToolError::Network(error.to_string()))?;
    if !response.is_ok() {
        return Err(ToolError::Download(format!(
            "Download failed with HTTP {}: {url}",
            response.status
        )));
    }
    std::fs::write(destination, &response.body)
        .map_err(|error| ToolError::Download(format!("{url}: {error}")))?;
    Ok(())
}

/// `findBinaryRecursively`: the first file named `binary_file_name` in a depth-first walk.
#[must_use]
pub fn find_binary_recursively(root_dir: &Path, binary_file_name: &str) -> Option<PathBuf> {
    let mut stack = vec![root_dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        // `readdirSync` order is byte-sorted names; the stack reverses it, and the original reverses
        // the same sorted list, so pushing in that order keeps the walk identical.
        let Ok(entries) = sorted_dir_entries(&current) else {
            continue;
        };
        for (name, file_type) in entries {
            let path = current.join(&name);
            if file_type.is_file() && name == binary_file_name {
                return Some(path);
            }
            if file_type.is_dir() {
                stack.push(path);
            }
        }
    }
    None
}

/// `extractTarGzArchive`: unpack a `.tar.gz` with `tar`.
pub fn extract_tar_gz_archive(
    archive: &Path,
    extract_dir: &Path,
    asset_name: &str,
) -> Result<(), ToolError> {
    match run_extraction(
        "tar",
        &["xzf", archive_arg(archive), "-C", dir_arg(extract_dir)],
    ) {
        None => Ok(()),
        Some(failure) => Err(ToolError::Unpack(format!(
            "Failed to extract {asset_name}: {failure}"
        ))),
    }
}

/// `extractZipArchive`: unpack a `.zip`, preferring Windows' bundled bsdtar.
pub fn extract_zip_archive(
    archive: &Path,
    extract_dir: &Path,
    asset_name: &str,
) -> Result<(), ToolError> {
    let mut failures = Vec::new();
    if cfg!(windows) {
        // Windows' `tar.exe` is bsdtar, which reads zip; Git Bash's GNU tar does not. Then the
        // PowerShell fallback, which is what the original does in that order.
        if let Some(failure) = run_extraction(
            &windows_tar_command(),
            &["xf", archive_arg(archive), "-C", dir_arg(extract_dir)],
        ) {
            failures.push(failure);
        } else {
            return Ok(());
        }
        let script = "& { param($archive, $destination) $ErrorActionPreference = 'Stop'; Expand-Archive -LiteralPath $archive -DestinationPath $destination -Force }";
        if let Some(failure) = run_extraction(
            "powershell.exe",
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                script,
                archive_arg(archive),
                dir_arg(extract_dir),
            ],
        ) {
            failures.push(failure);
        } else {
            return Ok(());
        }
    } else {
        if let Some(failure) = run_extraction(
            "unzip",
            &["-q", archive_arg(archive), "-d", dir_arg(extract_dir)],
        ) {
            failures.push(failure);
        } else {
            return Ok(());
        }
        if let Some(failure) = run_extraction(
            "tar",
            &["xf", archive_arg(archive), "-C", dir_arg(extract_dir)],
        ) {
            failures.push(failure);
        } else {
            return Ok(());
        }
    }
    Err(ToolError::Unpack(format!(
        "Failed to extract {asset_name}: {}",
        failures.join("; ")
    )))
}

/// `runExtractionCommand`: `None` on success, or the failure text.
fn run_extraction(command: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    match output {
        Ok(output) if output.status.success() => None,
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            if !stderr.is_empty() {
                return Some(format!("{command}: {stderr}"));
            }
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !stdout.is_empty() {
                return Some(format!("{command}: {stdout}"));
            }
            Some(format!(
                "{command}: exit status {}",
                exit_status_text(&output.status)
            ))
        }
        Err(error) => Some(format!("{command}: {error}")),
    }
}

/// The exit status as the original's `result.status ?? "unknown"` names it.
fn exit_status_text(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => code.to_string(),
        None => "unknown".to_owned(),
    }
}

/// `getWindowsTarCommand`: `%SystemRoot%\System32\tar.exe` when it exists.
fn windows_tar_command() -> String {
    let system_root = std::env::var("SystemRoot").ok();
    if let Some(root) = system_root.filter(|root| !root.is_empty()) {
        let tar = Path::new(&root).join("System32/tar.exe");
        if tar.exists() {
            return tar.to_string_lossy().into_owned();
        }
    }
    "tar.exe".to_owned()
}

/// The archive path as a command argument.
fn archive_arg(path: &Path) -> &str {
    // A `Path` that is not UTF-8 is not a path a release archive is downloaded to, because this
    // module built it by joining a UTF-8 asset name onto a UTF-8 directory.
    path.to_str().unwrap_or_default()
}

/// The extraction directory as a command argument.
fn dir_arg(path: &Path) -> &str {
    path.to_str().unwrap_or_default()
}

/// What [`ensure_tool`] answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnsuredTool {
    /// The program to run: a path, or a bare command name that is on `PATH`.
    pub path: String,
    /// The status messages the caller may show, in order.
    pub statuses: Vec<ToolStatus>,
}

/// `ensureTool`: the tool's path, downloading it if necessary.
///
/// `tools_dir` is pi's bin directory (`getBinDir()` in the original), and `command_exists` answers
/// whether a system command runs. The last is a callback because probing `PATH` is a process call a
/// host may want to answer differently; [`command_exists`] is the default.
pub async fn ensure_tool(
    tool: Tool,
    transport: &dyn ManagementFetch,
    tools_dir: &Path,
    target: &HostTarget,
    offline: bool,
    user_agent: &str,
    command_exists: impl Fn(&str) -> bool,
) -> Result<EnsuredTool, EnsuredTool> {
    let mut statuses = Vec::new();
    if let Some(path) = get_tool_path(tool, tools_dir, &command_exists) {
        return Ok(EnsuredTool { path, statuses });
    }

    if offline {
        statuses.push(ToolStatus {
            kind: ToolStatusKind::Warning,
            message: format!(
                "{} not found. Offline mode enabled, skipping download.",
                tool.display_name()
            ),
        });
        return Err(EnsuredTool {
            path: String::new(),
            statuses,
        });
    }

    // Android's Bionic libc cannot run the glibc builds, so the user installs from Termux instead.
    if target.platform == "android" {
        statuses.push(ToolStatus {
            kind: ToolStatusKind::Warning,
            message: format!(
                "{} not found. Install with: pkg install {}",
                tool.display_name(),
                tool.termux_package()
            ),
        });
        return Err(EnsuredTool {
            path: String::new(),
            statuses,
        });
    }

    if get_release_target(&target.platform, &target.arch).is_none() {
        statuses.push(ToolStatus {
            kind: ToolStatusKind::Warning,
            message: format!(
                "{} not found. Automatic download is not supported on {}/{}. Install {} with your system package manager.",
                tool.display_name(),
                target.platform,
                target.arch,
                tool.display_name()
            ),
        });
        return Err(EnsuredTool {
            path: String::new(),
            statuses,
        });
    }

    statuses.push(ToolStatus {
        kind: ToolStatusKind::Info,
        message: format!("{} not found. Downloading...", tool.display_name()),
    });

    match download_tool(tool, transport, tools_dir, target, user_agent).await {
        Ok(path) => {
            statuses.push(ToolStatus {
                kind: ToolStatusKind::Info,
                message: format!("{} installed to {}", tool.display_name(), path.display()),
            });
            Ok(EnsuredTool {
                path: path.to_string_lossy().into_owned(),
                statuses,
            })
        }
        Err(error) => {
            statuses.push(ToolStatus {
                kind: ToolStatusKind::Warning,
                message: format!("Failed to download {}: {error}", tool.display_name()),
            });
            Err(EnsuredTool {
                path: String::new(),
                statuses,
            })
        }
    }
}

/// `getToolPath`: dpi's own copy, then the system commands, then `None`.
#[must_use]
pub fn get_tool_path(
    tool: Tool,
    tools_dir: &Path,
    command_exists: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let binary = format!(
        "{}{}",
        tool.binary_name(),
        if cfg!(windows) { ".exe" } else { "" }
    );
    let local = tools_dir.join(binary);
    if local.exists() {
        return Some(local.to_string_lossy().into_owned());
    }
    tool.system_binary_names()
        .iter()
        .find(|name| command_exists(name))
        .map(|name| (*name).to_owned())
}

/// `downloadTool`: download, unpack and install one tool, returning the installed path.
pub async fn download_tool(
    tool: Tool,
    transport: &dyn ManagementFetch,
    tools_dir: &Path,
    target: &HostTarget,
    user_agent: &str,
) -> Result<PathBuf, ToolError> {
    let release_target = get_release_target(&target.platform, &target.arch).ok_or_else(|| {
        ToolError::UnsupportedTarget(format!(
            "Unsupported platform: {}/{}",
            target.platform, target.arch
        ))
    })?;

    // fd's darwin/x64 release is pinned to 10.3.0, so the version lookup is skipped there.
    let version = if tool == Tool::Fd && target.platform == "darwin" && target.arch == "x64" {
        "10.3.0".to_owned()
    } else {
        get_latest_version(transport, tool.repo(), user_agent).await?
    };
    let asset_name = tool.asset_name(&version, &release_target);

    std::fs::create_dir_all(tools_dir).map_err(|error| ToolError::Download(error.to_string()))?;

    let download_url = format!(
        "https://github.com/{}/releases/download/{}{}/{asset_name}",
        tool.repo(),
        tool.tag_prefix(),
        version
    );
    let archive_path = tools_dir.join(&asset_name);
    let binary_extension = if target.platform == "win32" {
        ".exe"
    } else {
        ""
    };
    let binary_name = format!("{}{binary_extension}", tool.binary_name());
    let binary_path = tools_dir.join(&binary_name);

    download_file(transport, &download_url, &archive_path).await?;

    // fd and rg download concurrently during startup, so the extraction directory is unique per run;
    // a fixed one would race.
    let extract_dir = tools_dir.join(format!("extract_tmp_{}", uuid_like()));
    std::fs::create_dir_all(&extract_dir)
        .map_err(|error| ToolError::Download(error.to_string()))?;

    let result = install_from_archive(
        &archive_path,
        &extract_dir,
        &asset_name,
        &binary_name,
        &binary_path,
        target,
    );
    // Cleanup is the original's `finally`.
    let _ = std::fs::remove_file(&archive_path);
    let _ = std::fs::remove_dir_all(&extract_dir);
    result?;
    Ok(binary_path)
}

/// Unpacks the archive, finds the binary and moves it into place.
fn install_from_archive(
    archive_path: &Path,
    extract_dir: &Path,
    asset_name: &str,
    binary_name: &str,
    binary_path: &Path,
    target: &HostTarget,
) -> Result<(), ToolError> {
    if asset_name.ends_with(".tar.gz") {
        extract_tar_gz_archive(archive_path, extract_dir, asset_name)?;
    } else if asset_name.ends_with(".zip") {
        extract_zip_archive(archive_path, extract_dir, asset_name)?;
    } else {
        return Err(ToolError::Unpack(format!(
            "Unsupported archive format: {asset_name}"
        )));
    }

    // Some archives hold the binary at the root, others nest it under a versioned directory.
    let nested = extract_dir.join(
        asset_name
            .trim_end_matches(".tar.gz")
            .trim_end_matches(".zip"),
    );
    let mut extracted = [nested.join(binary_name), extract_dir.join(binary_name)]
        .into_iter()
        .find(|candidate| candidate.exists());
    if extracted.is_none() {
        extracted = find_binary_recursively(extract_dir, binary_name);
    }
    let Some(extracted) = extracted else {
        return Err(ToolError::MissingBinary(format!(
            "Binary not found in archive: expected {binary_name} under {}",
            extract_dir.display()
        )));
    };

    std::fs::rename(&extracted, binary_path)
        .map_err(|error| ToolError::Unpack(error.to_string()))?;

    #[cfg(unix)]
    if target.platform != "win32" {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(binary_path, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| ToolError::Unpack(error.to_string()))?;
    }
    Ok(())
}

/// A run-unique suffix for the extraction directory, standing in for the original's pid, time and
/// random pair.
///
/// The crate owns no clock and no randomness, so this uses the pid and a process-local counter: two
/// concurrent downloads in one process get different directories, which is the property that makes the
/// name unique.
fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}_{sequence}", std::process::id())
}

/// `commandExists`: whether a system command runs, which is the original's `spawnSync(cmd, ["--version"])`.
///
/// A command that starts answers `true` whatever its exit code, because the original only checks for a
/// spawn error: `rg --version` and a tool that rejects `--version` are equally present.
#[must_use]
pub fn command_exists(command: &str) -> bool {
    std::process::Command::new(command)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// The user agent [`get_latest_version`] and [`download_file`] send.
#[must_use]
pub fn tools_user_agent(version: &str) -> String {
    get_dpi_user_agent(version, None)
}

/// The JSON value a status's kind is written as, which is what the original's `type` member is.
#[must_use]
pub fn status_kind_json(kind: ToolStatusKind) -> JsonValue {
    JsonValue::String(
        match kind {
            ToolStatusKind::Info => "info",
            ToolStatusKind::Warning => "warning",
        }
        .to_owned(),
    )
}

/// The `io::Result` a caller that treats every [`ToolError`] as fatal gets.
impl From<ToolError> for io::Error {
    fn from(error: ToolError) -> Self {
        io::Error::other(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// The process's temporary directory, which unit tests have but not as a Cargo variable.
    fn scratch_root() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("dpi-coding-agent-tools-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("the temp directory is writable");
        dir
    }

    use crate::utils::management_http::{FetchFuture, FetchResponse};

    /// The search pushes directories in `readdirSync` order, and a stack reverses that: the original
    /// pushes `sub-a` then `sub-b`, so it checks `sub-b` first.
    #[test]
    fn the_binary_search_pushes_directories_in_readdir_order() {
        let root = std::env::temp_dir().join(format!("dpi-tools-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // Created in reverse order: a filesystem that returns creation order would visit `sub-b` first.
        for name in ["sub-b", "sub-a"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("tool"), "").unwrap();
        }
        assert_eq!(
            find_binary_recursively(&root, "tool"),
            Some(root.join("sub-b").join("tool"))
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A transport that answers from a script and records the URLs it was asked for.
    struct Scripted {
        answers: RefCell<Vec<(u16, Vec<u8>)>>,
        requested: RefCell<Vec<String>>,
    }

    impl Scripted {
        fn new(answers: Vec<(u16, Vec<u8>)>) -> Self {
            Self {
                answers: RefCell::new(answers),
                requested: RefCell::new(Vec::new()),
            }
        }
    }

    impl ManagementFetch for Scripted {
        fn fetch(&self, request: &FetchRequest, _timeout: Option<u64>) -> FetchFuture<'_> {
            self.requested.borrow_mut().push(request.url.clone());
            let answer = self.answers.borrow_mut().remove(0);
            Box::pin(async move {
                Ok(FetchResponse {
                    status: answer.0,
                    body: answer.1,
                })
            })
        }
    }

    #[test]
    fn the_release_target_covers_only_x64_and_arm64() {
        assert_eq!(
            get_release_target("darwin", "arm64"),
            Some("aarch64-apple-darwin.tar.gz".to_owned())
        );
        assert_eq!(
            get_release_target("linux", "x64"),
            Some("x86_64-unknown-linux-musl.tar.gz".to_owned())
        );
        assert_eq!(
            get_release_target("win32", "x64"),
            Some("x86_64-pc-windows-msvc.zip".to_owned())
        );
        // An unmapped architecture must not fall back to an x86-64 binary.
        assert_eq!(get_release_target("linux", "arm"), None);
        assert_eq!(get_release_target("freebsd", "x64"), None);
    }

    #[test]
    fn the_asset_names_match_the_release_layout() {
        assert_eq!(
            Tool::Fd.asset_name("10.3.0", "a.tar.gz"),
            "fd-v10.3.0-a.tar.gz"
        );
        assert_eq!(
            Tool::Rg.asset_name("14.1.0", "a.tar.gz"),
            "ripgrep-14.1.0-a.tar.gz"
        );
    }

    #[test]
    fn offline_mode_reads_the_environment_the_way_the_original_does() {
        assert!(!is_offline_mode_enabled(None));
        assert!(!is_offline_mode_enabled(Some("")));
        assert!(is_offline_mode_enabled(Some("1")));
        assert!(is_offline_mode_enabled(Some("TRUE")));
        assert!(is_offline_mode_enabled(Some("yes")));
        assert!(!is_offline_mode_enabled(Some("0")));
    }

    #[tokio::test]
    async fn the_latest_version_comes_from_the_redirect_not_the_api() {
        let transport = Scripted::new(vec![(
            302,
            b"https://github.com/sharkdp/fd/releases/tag/v10.3.0".to_vec(),
        )]);
        let version = get_latest_version(&transport, "sharkdp/fd", "dpi/1")
            .await
            .expect("a redirect");
        assert_eq!(version, "10.3.0");
        assert_eq!(
            transport.requested.borrow()[0],
            "https://github.com/sharkdp/fd/releases/latest"
        );
    }

    #[tokio::test]
    async fn a_release_page_without_a_redirect_is_an_error() {
        let transport = Scripted::new(vec![(200, Vec::new())]);
        assert!(matches!(
            get_latest_version(&transport, "sharkdp/fd", "dpi/1").await,
            Err(ToolError::LatestVersion(_))
        ));
    }

    #[test]
    fn a_tag_is_decoded_and_loses_its_prefix() {
        assert_eq!(
            parse_release_tag("https://github.com/a/b/releases/tag/v10.3.0", "a/b").unwrap(),
            "10.3.0"
        );
        assert_eq!(
            parse_release_tag("https://github.com/a/b/releases/tag/14.1.0", "a/b").unwrap(),
            "14.1.0"
        );
        assert_eq!(
            parse_release_tag("https://github.com/a/b/releases/tag/v1%2E2", "a/b").unwrap(),
            "1.2"
        );
        assert!(parse_release_tag("https://github.com/a/b/releases", "a/b").is_err());
    }

    #[test]
    fn a_tool_found_in_the_tools_directory_wins_over_the_path() {
        let dir = scratch_root().join("coding-agent-tools-local");
        std::fs::create_dir_all(&dir).expect("the tmpdir is writable");
        let binary = format!(
            "{}{}",
            Tool::Rg.binary_name(),
            if cfg!(windows) { ".exe" } else { "" }
        );
        std::fs::write(dir.join(&binary), b"x").expect("the binary stub");
        let path = get_tool_path(Tool::Rg, &dir, &|_| true).expect("the local copy");
        assert_eq!(Path::new(&path), dir.join(&binary));
    }

    #[test]
    fn a_system_command_is_answered_with_its_name() {
        let dir = scratch_root().join("coding-agent-tools-empty");
        std::fs::create_dir_all(&dir).expect("the tmpdir is writable");
        // `fd` is not present, `fdfind` is: the second candidate must be the answer.
        let path = get_tool_path(Tool::Fd, &dir, &|name| name == "fdfind");
        assert_eq!(path, Some("fdfind".to_owned()));
        assert_eq!(get_tool_path(Tool::Fd, &dir, &|_| false), None);
    }

    #[tokio::test]
    async fn offline_mode_reports_a_warning_and_no_path() {
        struct Never;
        impl ManagementFetch for Never {
            fn fetch(&self, _request: &FetchRequest, _timeout: Option<u64>) -> FetchFuture<'_> {
                Box::pin(async { Err(crate::utils::management_http::FetchError::Cancelled) })
            }
        }
        let dir = scratch_root().join("coding-agent-tools-offline");
        std::fs::create_dir_all(&dir).expect("the tmpdir is writable");
        let target = HostTarget {
            platform: "linux".to_owned(),
            arch: "x64".to_owned(),
        };
        let result = ensure_tool(Tool::Rg, &Never, &dir, &target, true, "dpi/1", |_| false).await;
        let reported = result.expect_err("offline mode does not download");
        assert_eq!(reported.statuses.len(), 1);
        assert_eq!(reported.statuses[0].kind, ToolStatusKind::Warning);
        assert!(
            reported.statuses[0]
                .message
                .contains("Offline mode enabled")
        );
    }

    #[tokio::test]
    async fn an_unsupported_target_is_reported_rather_than_downloaded() {
        struct Never;
        impl ManagementFetch for Never {
            fn fetch(&self, _request: &FetchRequest, _timeout: Option<u64>) -> FetchFuture<'_> {
                Box::pin(async { Err(crate::utils::management_http::FetchError::Cancelled) })
            }
        }
        let dir = scratch_root().join("coding-agent-tools-arch");
        std::fs::create_dir_all(&dir).expect("the tmpdir is writable");
        let target = HostTarget {
            platform: "linux".to_owned(),
            arch: "arm".to_owned(),
        };
        let reported = ensure_tool(Tool::Rg, &Never, &dir, &target, false, "dpi/1", |_| false)
            .await
            .expect_err("an arm host has no prebuilt archive");
        assert!(reported.statuses[0].message.contains("not supported"));
    }

    #[tokio::test]
    async fn an_existing_tool_is_answered_without_a_download() {
        struct Never;
        impl ManagementFetch for Never {
            fn fetch(&self, _request: &FetchRequest, _timeout: Option<u64>) -> FetchFuture<'_> {
                Box::pin(async { Err(crate::utils::management_http::FetchError::Cancelled) })
            }
        }
        let dir = scratch_root().join("coding-agent-tools-present");
        std::fs::create_dir_all(&dir).expect("the tmpdir is writable");
        let target = HostTarget {
            platform: "linux".to_owned(),
            arch: "x64".to_owned(),
        };
        let answer = ensure_tool(Tool::Rg, &Never, &dir, &target, false, "dpi/1", |name| {
            name == "rg"
        })
        .await
        .expect("a system rg");
        assert_eq!(answer.path, "rg");
        assert!(answer.statuses.is_empty());
    }

    #[test]
    fn the_binary_walk_finds_a_nested_binary() {
        let root = scratch_root().join("coding-agent-tools-walk");
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("ripgrep-14.1.0-aarch64-apple-darwin");
        std::fs::create_dir_all(&nested).expect("the nested dir");
        let binary = nested.join("rg");
        std::fs::write(&binary, b"x").expect("the binary stub");
        assert_eq!(find_binary_recursively(&root, "rg"), Some(binary));
        assert_eq!(find_binary_recursively(&root, "fd"), None);
    }
}
