// Docker orchestration for documentation evals, `packages/evals/src/docker.ts`.
//
// Builds two dpi images (`without_docs`, `with_docs`), then runs discovery and individual tasks in
// `docker run` containers. The command construction is pure and tested; [`execute`] shells out to
// `docker`, matching `spawnSync(..., { stdio })`. `package_root` / `repository_root` are passed in
// (the original derives them from `import.meta.url`; a Rust crate's location is not the original's).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::plan::{DocumentationVariant, EvalTask};
use crate::sha::sha256_hex;

/// `BuiltImages`, `Record<DocumentationVariant, { name, id }>`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BuiltImages {
    /// `without_docs` image.
    pub without_docs: BuiltImage,
    /// `with_docs` image.
    pub with_docs: BuiltImage,
}

impl BuiltImages {
    /// Lookup by variant.
    #[must_use]
    pub fn for_variant(&self, variant: DocumentationVariant) -> &BuiltImage {
        match variant {
            DocumentationVariant::WithoutDocs => &self.without_docs,
            DocumentationVariant::WithDocs => &self.with_docs,
        }
    }

    fn for_variant_mut(&mut self, variant: DocumentationVariant) -> &mut BuiltImage {
        match variant {
            DocumentationVariant::WithoutDocs => &mut self.without_docs,
            DocumentationVariant::WithDocs => &mut self.with_docs,
        }
    }
}

/// One built image.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BuiltImage {
    /// Image name/tag.
    pub name: String,
    /// `docker image inspect` id.
    pub id: String,
}

/// `DockerContext`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockerContext {
    /// Built images.
    pub images: BuiltImages,
    /// Root artifact directory (`.eval/<run>`).
    pub artifact_directory: PathBuf,
    /// Host path to `auth.json`, bind-mounted read-only.
    pub auth_path: PathBuf,
    /// `DPI_PROVIDER`.
    pub provider: String,
    /// `DPI_MODEL`.
    pub model: String,
    /// `DPI_EVAL_RUNS_PER_VARIANT`.
    pub runs_per_variant: u32,
    /// `docker build`/`docker run` working directory; the original's `packageRoot`.
    pub package_root: PathBuf,
}

/// Error from docker orchestration, the original's `Error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockerError(pub String);

impl std::fmt::Display for DockerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for DockerError {}

/// `execute`: `spawnSync`, `capture` pipes stdout; stderr always inherits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecOutput {
    /// Exit status (`result.status ?? 1`).
    pub status: i32,
    /// Captured stdout when `capture`, else `""`.
    pub stdout: String,
}

/// `execute(command, args, capture)`. `Err` on spawn failure (`result.error`).
pub fn execute(
    command: &str,
    args: &[String],
    capture: bool,
    cwd: &Path,
) -> Result<ExecOutput, DockerError> {
    let mut child = Command::new(command);
    child.args(args).current_dir(cwd).stderr(Stdio::inherit());
    if capture {
        child.stdin(Stdio::null()).stdout(Stdio::piped());
    } else {
        child.stdin(Stdio::inherit()).stdout(Stdio::inherit());
    }
    let output = child
        .output()
        .map_err(|error| DockerError(error.to_string()))?;
    Ok(ExecOutput {
        status: output.status.code().unwrap_or(1),
        stdout: if capture {
            String::from_utf8_lossy(&output.stdout).into_owned()
        } else {
            String::new()
        },
    })
}

/// `requireSuccess`.
fn require_success(command: &str, args: &[String], cwd: &Path) -> Result<(), DockerError> {
    let status = execute(command, args, false, cwd)?.status;
    if status != 0 {
        return Err(DockerError(format!(
            "{command} exited with status {status}."
        )));
    }
    Ok(())
}

/// `buildImages`. Image prefix `dpi-evals-<sha256(repositoryRoot).slice(0,12)>`.
pub fn build_images(
    package_root: &Path,
    repository_root: &Path,
) -> Result<BuiltImages, DockerError> {
    let prefix = format!(
        "dpi-evals-{}",
        &sha256_hex(repository_root.to_string_lossy().as_bytes())[..12]
    );
    let mut images = BuiltImages {
        without_docs: BuiltImage {
            name: format!("{prefix}-without-docs:local"),
            id: String::new(),
        },
        with_docs: BuiltImage {
            name: format!("{prefix}-with-docs:local"),
            id: String::new(),
        },
    };
    for variant in [
        DocumentationVariant::WithoutDocs,
        DocumentationVariant::WithDocs,
    ] {
        let name = images.for_variant(variant).name.clone();
        require_success(
            "docker",
            &[
                "build".to_string(),
                "--target".to_string(),
                variant.as_str().to_string(),
                "--tag".to_string(),
                name.clone(),
                "--file".to_string(),
                package_root
                    .join("docker")
                    .join("Dockerfile")
                    .to_string_lossy()
                    .into_owned(),
                repository_root.to_string_lossy().into_owned(),
            ],
            package_root,
        )?;
        let inspected = execute(
            "docker",
            &[
                "image".to_string(),
                "inspect".to_string(),
                "--format".to_string(),
                "{{.Id}}".to_string(),
                name.clone(),
            ],
            true,
            package_root,
        )?;
        if inspected.status != 0 || inspected.stdout.trim().is_empty() {
            return Err(DockerError(format!("Cannot inspect {name}.")));
        }
        images.for_variant_mut(variant).id = inspected.stdout.trim().to_string();
    }
    Ok(images)
}

/// `requireEvalAuthFile`: `DPI_CODING_AGENT_DIR` or `~/.dpi/agent`, `auth.json`, JSON object with a `provider` key.
pub fn require_eval_auth_file(
    provider: &str,
    environment: &BTreeMap<String, String>,
) -> Result<PathBuf, DockerError> {
    let base = match environment.get("DPI_CODING_AGENT_DIR") {
        Some(dir) if !dir.is_empty() => absolute(Path::new(dir)),
        _ => home_dir(environment).join(".dpi").join("agent"),
    };
    let path = base.join("auth.json");
    if !path.is_file() {
        return Err(DockerError(format!(
            "Eval authentication file does not exist: {}",
            path.display()
        )));
    }
    // The original attaches the parse failure as `cause`; its message names only the file.
    let text = std::fs::read_to_string(&path).map_err(|_| {
        DockerError(format!(
            "Eval authentication file is invalid: {}",
            path.display()
        ))
    })?;
    let credentials: dpi_ai_core::JsonValue = serde_json::from_str(&text).map_err(|_| {
        DockerError(format!(
            "Eval authentication file is invalid: {}",
            path.display()
        ))
    })?;
    // `typeof credentials === 'object' && !Array.isArray && Object.hasOwn(credentials, provider)`.
    let has_provider = credentials
        .as_object()
        .is_some_and(|object| object.contains_key(provider));
    if !has_provider {
        return Err(DockerError(format!(
            "Eval authentication file has no credential for provider {provider}."
        )));
    }
    Ok(path)
}

fn home_dir(environment: &BTreeMap<String, String>) -> PathBuf {
    environment
        .get("HOME")
        .or_else(|| environment.get("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `resolve(path)`.
fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn environment(name: &str, value: &str) -> [String; 2] {
    ["--env".to_string(), format!("{name}={value}")]
}

/// `dockerArgs`, pure; `mode 0o700` mkdir on `output_directory`.
pub fn docker_args(
    context: &DockerContext,
    variant: DocumentationVariant,
    output_directory: &Path,
    entrypoint_args: &[String],
) -> Result<Vec<String>, DockerError> {
    std::fs::create_dir_all(output_directory).map_err(|error| DockerError(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(output_directory, std::fs::Permissions::from_mode(0o700));
    }
    let mut args: Vec<String> = vec![
        "run".to_string(),
        "--rm".to_string(),
        "--read-only".to_string(),
        "--tmpfs".to_string(),
        "/tmp:rw,exec,mode=1777".to_string(),
        "--tmpfs".to_string(),
        "/repo/node_modules/.vite-temp:rw,exec,mode=1777".to_string(),
        "--mount".to_string(),
        format!(
            "type=bind,source={},target=/artifacts",
            output_directory.to_string_lossy()
        ),
    ];
    for (name, value) in [
        ("DPI_EVAL_ARTIFACT_DIR", "/artifacts".to_string()),
        (
            "DPI_EVAL_RUNS_PER_VARIANT",
            context.runs_per_variant.to_string(),
        ),
        ("DPI_EVAL_SANDBOX_UID", "65532".to_string()),
        ("DPI_EVAL_SANDBOX_GID", "65532".to_string()),
        ("DPI_PROVIDER", context.provider.clone()),
        ("DPI_MODEL", context.model.clone()),
    ] {
        args.extend(environment(name, &value));
    }
    // `typeof process.getuid === 'function'`.
    #[cfg(unix)]
    {
        // `typeof process.getuid === 'function'`.
        let (uid, gid) = unix_ids();
        args.extend(environment("DPI_EVAL_ARTIFACT_UID", &uid.to_string()));
        args.extend(environment("DPI_EVAL_ARTIFACT_GID", &gid.to_string()));
    }
    args.push("--mount".to_string());
    args.push(format!(
        "type=bind,source={},target=/run/dpi-eval-secrets/auth.json,readonly",
        context.auth_path.to_string_lossy()
    ));
    args.push(context.images.for_variant(variant).name.clone());
    args.extend(entrypoint_args.iter().cloned());
    Ok(args)
}

/// `process.getuid()` / `process.getgid()`.
#[cfg(unix)]
#[allow(unsafe_code)]
fn unix_ids() -> (u32, u32) {
    // SAFETY: `getuid`/`getgid` read process state, cannot fail, and touch no memory.
    unsafe { (libc::getuid(), libc::getgid()) }
}

/// `createDockerContext`.
#[must_use]
pub fn create_docker_context(
    images: BuiltImages,
    artifact_directory: PathBuf,
    auth_path: PathBuf,
    provider: String,
    model: String,
    runs_per_variant: u32,
    package_root: PathBuf,
) -> DockerContext {
    DockerContext {
        images,
        artifact_directory,
        auth_path,
        provider,
        model,
        runs_per_variant,
        package_root,
    }
}

/// `discoverCases`. Returns the `discovered-tests.json` path in the variant's output directory.
pub fn discover_cases(
    context: &DockerContext,
    variant: DocumentationVariant,
    files: &[String],
    vitest_args: &[String],
) -> Result<PathBuf, DockerError> {
    let output_directory = context
        .artifact_directory
        .join("discovery")
        .join(variant.as_str());
    let mut entrypoint_args: Vec<String> = vec![
        "--discover".to_string(),
        "--project".to_string(),
        "docs".to_string(),
    ];
    entrypoint_args.extend(files.iter().cloned());
    entrypoint_args.extend(vitest_args.iter().cloned());
    let args = docker_args(context, variant, &output_directory, &entrypoint_args)?;
    let status = execute("docker", &args, false, &context.package_root)?.status;
    if status != 0 {
        return Err(DockerError(format!(
            "{} eval discovery failed.",
            variant.as_str()
        )));
    }
    Ok(output_directory.join("discovered-tests.json"))
}

/// `taskDirectoryName`: `sha256(JSON.stringify([evalSet, caseId, variant, model, runNumber]))`.
#[must_use]
pub fn task_directory_name(task: &EvalTask) -> String {
    let identity = serde_json::to_string(&(
        task.eval_set.as_str(),
        task.case_id.as_str(),
        task.variant.as_str(),
        task.model.as_str(),
        task.run_number,
    ))
    .expect("string tuple serializes");
    sha256_hex(identity.as_bytes())
}

/// `runTask`. Returns the `vitest.json` path when present; `Err` is never produced for task failure
/// (`execute` status is ignored); `Ok(None)` means no report was written.
pub fn run_task(context: &DockerContext, task: &EvalTask) -> Result<Option<PathBuf>, DockerError> {
    let output_directory = context
        .artifact_directory
        .join("tasks")
        .join(task_directory_name(task));
    let test_name = format!("{} {}", task.eval_set, task.case_id);
    let exact_name = format!("^{}$", escape_regexp(&test_name));
    let args = docker_args(
        context,
        task.variant,
        &output_directory,
        &[
            "--project".to_string(),
            "docs".to_string(),
            task.file.clone(),
            "--testNamePattern".to_string(),
            exact_name,
        ],
    )?;
    let _ = execute("docker", &args, false, &context.package_root)?;
    let report_path = output_directory.join("vitest.json");
    Ok(report_path.exists().then_some(report_path))
}

/// JS `testName.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")`.
#[must_use]
pub fn escape_regexp(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(
            character,
            '.' | '*' | '+' | '?' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\'
        ) {
            out.push('\\');
        }
        out.push(character);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_regexp_escapes_all_specials() {
        assert_eq!(
            escape_regexp("a.b*c+d?e^f$g{h}i(j)k|l[m]n\\o"),
            "a\\.b\\*c\\+d\\?e\\^f\\$g\\{h\\}i\\(j\\)k\\|l\\[m\\]n\\\\o"
        );
    }

    #[test]
    fn task_directory_name_is_stable_sha256() {
        let task = EvalTask {
            file: "f".to_string(),
            full_name: "s c".to_string(),
            eval_set: "s".to_string(),
            case_id: "c".to_string(),
            variant: DocumentationVariant::WithDocs,
            model: "p/m".to_string(),
            run_number: 1,
        };
        // sha256 of ["s","c","with_docs","p/m",1]
        let name = task_directory_name(&task);
        assert_eq!(name.len(), 64);
        assert!(name.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
